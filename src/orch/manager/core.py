"""The manager: the only DB writer, one main thread (DESIGN §2.1, §2.2, §14 P1a).

Threading model (P1a wave 2/3): ONE main thread owns the read-write connection
and does every DB write; each state change is one ``with conn:`` plus
``events.emit``. Long work (worker CLI runs, R2 checks, judge runs, candidate
builds) runs on worker threads that never open the DB: they post a callback
onto a queue that the main loop drains. Human requests arriving on socket
threads are handed to the main thread the same way and answered within a few
seconds (``handle``).

``tick()`` is one deterministic iteration (heartbeat, stop-request file, thread
results, human requests, measurement and shedding, scheduling, dispatch of
checks, judges and merges). ``run_forever()`` repeats it every ``tick_s`` or
when a thread posts a result. Tests drive ``tick()`` themselves with an
injected clock.

No fixed concurrency count exists: admission (§17.3) decides how many workers
run; checks, judges and merges are bounded only by the cards in those states.
"""

from __future__ import annotations

import contextlib
import fcntl
import os
import queue
import re
import stat
import statistics
import sys
import threading
import time
import traceback
from collections.abc import Callable, Collection, Mapping, Sequence
from concurrent.futures import Future
from concurrent.futures import TimeoutError as FutureTimeout
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Protocol

from orch import agyhome, events, owner_names, proc
from orch import problem_codes as pc
from orch.adapters.agy import HARNESS as AGY_HARNESS
from orch.adapters.base import WorkerAdapter
from orch.admission import GiB, MacPoint, Mode, Reservation, ShedCandidate, pick_victim
from orch.control.schema import (
    AGY_LOGIN_HOMES_DEFAULT,
    DOCKER_KINDS,
    ControlConfig,
    ControlError,
    HostConfig,
    parse_control,
)
from orch.creds import CredentialSource
from orch.gitops import CommitIdentity
from orch.handoff import strip_controls
from orch.human import protocol, render
from orch.human.identity import IdentityGate
from orch.human.protocol import ErrorCode, Request, Response, fail
from orch.human.render import AGY_LOGIN_KV, CLI_REFUSED_KV, PAUSE_KV_KEY
from orch.human.server import (
    HumanServer,
    PeerCheck,
    PeerContext,
    Refusal,
    check_socket_path,
    make_peer_check,
)
from orch.manager.checking import CheckMixin
from orch.manager.judging import JudgeMixin
from orch.manager.merging import MergeMixin
from orch.manager.ops import OpsMixin
from orch.manager.places import MAC_PLACE, Places
from orch.manager.recovery import RecoveryMixin
from orch.manager.repos import Canonicals
from orch.manager.schedule import CLI_UPGRADE_KO, HARNESS_OFF_KO, ScheduleMixin
from orch.manager.setup_checks import SetupChecksMixin
from orch.model import Card, CardState, MergeStatus, NoticeKind, Offering
from orch.pipeline import Baseline, R2Plan
from orch.router import BundleKey, BundleState, disable_reason_ko, login_seat_limit
from orch.runners.base import R2Backend
from orch.session import clean_text
from orch.store import db as storedb
from orch.store import repo as store
from orch.store.db import Connection
from orch.types import Outcome

__all__ = ["AgyLoginResult", "CliPins", "Manager", "ManagerLocked", "RunningAttempt", "SideJob"]

#: P1a-DEFAULT: a human request waits this long for the main thread (§19.3 "answer < ~5 s");
#: shorter than the CLI's own 5 s wait, so the person reads the manager's answer.
HUMAN_TIMEOUT_S = 4.0
#: P1a-DEFAULT: `orch stop` waits at most this long for the main thread to record the stop.
#: The running attempts are told to stop before that wait; a full stop not yet recorded
#: by then is made durable with the stop-request file (§11.2, the CLI's 3 s budget).
STOP_ANSWER_S = 2.0
#: P1a-DEFAULT: judge run deadline (§8.2); the judge reads only a snapshot.
JUDGE_TIMEOUT_S = 20 * 60.0
#: P1a-DEFAULT: one R2 job (all commands of one check stage) may take this long.
R2_TIMEOUT_S = 30 * 60.0
#: P1a-DEFAULT: R2 container limits (§7.1 R2); hosts.toml has no per-job limits yet.
R2_MEMORY_MB = 2048
R2_CPUS = 2.0
R2_PIDS = 512
#: P1a-DEFAULT: a Mac-hosted VM host without memory_gib_hint counts as 2 GiB (§14 P1a,
#: docker_local "Docker 메모리 2GiB 정도", §17.4).
MAC_VM_DEFAULT_GIB = 2.0
#: P1a-DEFAULT: an R2 backend that could not be built is tried again after this long.
R2_RETRY_S = 60.0
#: P1a-DEFAULT: merge back-pressure (§12) uses the median of this many recent merges ...
MERGE_TIME_SAMPLES = 10
#: ... and this per-merge time until 3 merges of the repo were measured.
MERGE_TIME_PRIOR_S = 5 * 60.0
MERGE_TIME_MIN_SAMPLES = 3
#: Environment keys the manager passes to workers as their source environment; the
#: adapters' allowlists pick from these (§7.2). The manager holds no secret in it.
SOURCE_ENV_KEYS = ("PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ")

#: P1a-DEFAULT (owner decision 3): the CLIs on PATH are judged for following (``orch.cliver``,
#: free: ``--version`` and ``--help`` only) at manager start and then this often.
CLI_FOLLOW_EVERY_S = 6 * 3600.0
#: P1a-DEFAULT: while a CLI has nothing orch can run (offerings off because no copy could
#: be pinned, a drift with nothing to go back to, a vendor-forced update), the CLI on PATH
#: is looked at this often instead (cheap: nothing runs while the PATH file is unchanged).
CLI_STOPPED_RECHECK_S = 600.0
#: Follow-ups run again at once after one that pinned another copy first
#: (``FollowUp.judge_again``), at most this many times in a row.
CLI_JUDGE_AGAIN_MAX = 3
#: P1a-DEFAULT (owner decision 5): the free ``agy usage`` login check runs at manager start,
#: when an agy offering is turned on, and this often while one is on ...
AGY_LOGIN_EVERY_S = 6 * 3600.0
#: P1a-DEFAULT: ... and this often while the login is needed: the agy offerings it turned
#: off come back on once a check passes.
AGY_LOGIN_RECHECK_S = 15 * 60.0
#: ``offerings.disabled_reason`` prefix of an agy offering the login check turned off.
AGY_LOGIN_OFF_KO = "agy 로그인 필요"
AGY_LOGIN_OK_KO = "agy 로그인을 확인해 다시 켬"
#: P1a-DEFAULT reading of owner decision 5: card states that move without the person while
#: nothing stops them (``awake_needed`` lists the waits on the person).
AWAKE_STATES = (
    CardState.READY,
    CardState.RUNNING,
    CardState.CHECKING,
    CardState.RED_CHECK,
    CardState.JUDGING,
    CardState.QUEUED,
    CardState.MERGING,
)
#: ... of those, the ones that need an R2 place (§7.1 R2): they wait on the person when no
#: docker host is on.
R2_STATES = frozenset({CardState.CHECKING, CardState.RED_CHECK, CardState.QUEUED, CardState.MERGING})


#: A CLI version followed, not followed or rolled back (owner decision 3); the payload's
#: "about" is "cli_version" or "cli_rollback".
KIND_CLI_VERSION = events.Kind.CLI_VERSION
#: The result of the manager's agy login check (owner decision 5).
KIND_AGY_LOGIN = events.Kind.AGY_LOGIN
#: A human request the peer check refused or limited (owner decision 2).
KIND_PEER_REFUSED = events.Kind.PEER_REFUSED

# Why a running attempt was asked to stop (decides the card's next state).
STOP_ALL = "stop_all"  # orch stop (all) or the stop-request file: card STOPPED
STOP_CARD = "stop_card"  # orch stop --card: card STOPPED
STOP_ROUTE = "stop_route"  # orch stop --offering/--vendor: card READY, other offering next
SHED = "shed"  # §17.5 stage 3: card READY, not counted
CANCEL = "cancel"  # goal cancelled: card CANCELLED
SHUTDOWN = "shutdown"  # manager exit: card READY

MSG_LOCKED = "관리 프로그램이 이미 실행 중입니다"
MSG_BUSY = "관리 프로그램이 바쁩니다. 잠시 뒤 다시 하세요"
MSG_STILL_RUNNING = (
    "요청을 아직 처리하고 있습니다. 끝나면 그대로 반영되니 다시 하지 말고 잠시 뒤 orch events로 확인하세요"
)
MSG_INTERNAL = "관리 프로그램 내부 오류입니다. orch events를 확인하세요"
MSG_NO_POLICY = "제어 파일이 아직 반영되지 않아 작업을 시작하지 않습니다 (orch policy diff → apply)"


class ManagerLocked(RuntimeError):
    """Another manager holds the manager lock (§2.1: one manager per user)."""


class CliPins(Protocol):
    """orch's pinned CLI copies as the manager uses them (owner decision 3; production:
    ``orch.manager.__main__.PinnedExe`` over ``orch.cliver``). Both methods are called on
    worker threads and never touch the DB."""

    def follow_up(self) -> Sequence[Any]:
        """Judge each harness's CLI on PATH; ``cliver.FollowUp`` per harness (slow)."""
        ...

    def note_attempt(
        self,
        harness: str,
        exe: str,
        *,
        drift: bool,
        reason: str = "harness_drift",
        codes: Sequence[str] = (),
        card: str | None = None,
        upgrade: bool = False,
    ) -> Any | None:
        """One finished run of ``exe`` on ``card``; a ``cliver.Rollback`` when its drift
        (shown by ``codes``, ``Classification.drift_codes``) rolled the version back, left
        the CLI with nothing to run, or changed nothing yet (``again``), or when the vendor
        refused it (``upgrade``), else None."""
        ...


@dataclass(frozen=True)
class AgyLoginResult:
    """One free ``agy usage`` check of the agy login (owner decision 5).

    ``state``: "ok" (logged in), "auth" (not logged in: the agy offerings go off) or
    "error" (could not tell: a network error, a timeout, an unknown answer; nothing
    changes). ``reason_ko``: short, redacted, for the person.
    """

    state: str
    reason_ko: str = ""
    #: Login homes found not logged in ("auth"), whatever ``state`` says: no run is placed
    #: in them until a later check finds them logged in (owner decision 2026-12-07).
    bad_homes: frozenset[Path] = frozenset()


@dataclass
class RunningAttempt:
    """An attempt whose worker thread is still running (main-thread state)."""

    attempt_id: str
    card_id: str
    lineage_id: str
    repo_id: str
    offering: Offering
    place: str
    started_at: float
    peak: int
    #: Read by ``run_attempt`` as an external stop (StopReason.EXTERNAL).
    stop: threading.Event = field(default_factory=threading.Event)
    shed_flag: threading.Event = field(default_factory=threading.Event)
    stop_kind: str | None = None
    pgid: int | None = None
    #: Measured phys_footprint of the attempt's process tree (§17.2); 0 until measured.
    current: int = 0
    samples: int = 0
    pressured: int = 0
    stop_detail: str = ""
    #: The agy login home this attempt holds (``Manager.pick_login_home``, §6.3).
    login_home: Path | None = None

    def pressure_fraction(self) -> float:
        """Share of the attempt's samples with the place under pressure (§5 timeout rule)."""
        return self.pressured / self.samples if self.samples else 0.0

    def request_stop(self, kind: str, detail: str) -> None:
        if self.stop_kind is None:
            self.stop_kind = kind
        if kind == SHED:
            self.shed_flag.set()  # set BEFORE the stop request (W2-A contract)
        self.stop_detail = self.stop_detail or detail
        self.stop.set()


@dataclass
class SideJob:
    """A judge run, an R2 check job or a merge (candidate and recheck) running for a
    card on a worker thread (main-thread state; read by any thread through
    ``_retry_copy``).

    §11.2: a full stop ends every worker process group and cancels running remote
    jobs, and a judge is a worker (§0 작업자). ``stop`` reaches the judge's
    ``proc.run`` (immediately: an R0 judge has no work to keep) and the job's R2
    backend (``runners.base.StoppableBackend``); a result that comes back after a
    stop is not applied (``Manager.side_dropped``).
    """

    card_id: str
    kind: str  # "judge" | "checks" | "merge"
    offering: Offering | None = None
    stop: proc.StopRequest = field(default_factory=proc.StopRequest)
    stop_kind: str | None = None
    #: Process group of a running judge CLI (its self-deadline wrapper), once spawned.
    pgid: int | None = None
    #: The agy login home a judge holds (``Manager.pick_login_home``, §6.3).
    login_home: Path | None = None

    def request_stop(self, kind: str, detail: str) -> bool:
        if self.stop_kind is not None:
            return False
        self.stop_kind = kind
        self.stop.request(proc.StopReason.EXTERNAL, detail, immediate=True)
        return True

    def matches(self, scope: str, target: str | None) -> bool:
        """Is this job covered by a stop of ``scope``/``target``? An offering or vendor
        stop reaches only judges, the jobs that run an offering."""
        if scope == "all":
            return True
        if scope == "card":
            return self.card_id == target
        if self.offering is None:
            return False
        if scope == "offering":
            return self.offering.id == target
        return scope == "vendor" and self.offering.model_vendor == target


class Manager(ScheduleMixin, CheckMixin, JudgeMixin, MergeMixin, OpsMixin, RecoveryMixin, SetupChecksMixin):
    """The P1a manager. See the module docstring.

    Injection points (production wiring in ``orch.manager.__main__``):

    - ``clock``: epoch seconds for every DB time, the router and admission.
      Worker deadlines use real time (the self-deadline wrapper is a separate process).
    - ``adapters``: harness -> WorkerAdapter; ``exe_for``: harness -> pinned CLI path
      (called on a worker thread, may run detection); ``credential_source``: the
      keychain (read on a worker thread only).
    - ``r2_factory``: HostConfig -> R2Backend for the first enabled docker host.
    - ``measure``: one Mac measurement point, or None when it could not be read.
    - ``footprint``: process-group ids of running attempts -> their measured memory
      (phys_footprint of each process tree, §17.2); None: not measured (current 0).
    - ``judge_run``: replaces ``proc.run`` inside ``judge.run_judge`` (tests).
    - ``attempt_kwargs``: extra keyword arguments for ``attempt.run_attempt``
      (tests shorten graces and ticks); ``attempt_timeout_s``: override of the
      card's ``timeout_min`` (tests); ``judge_timeout_s``, ``r2_timeout_s``.
    - ``identity`` / ``peer_check``: for the human socket (``serve_socket``).
    - ``cli``: orch's pinned CLI copies (``CliPins``, owner decision 3): followed at start
      and every CLI_FOLLOW_EVERY_S, probation after each run. None: not followed.
    - ``agy_login``: one ``agy usage`` login check of every login home (``AgyLoginResult``,
      owner decision 5), called on a worker thread. None: not checked.
    - ``agy_usage``: (model, login home) -> whether ``agy usage`` in that home shows quota
      left for the model (DN-12, §4.4 rule 9), called once on the attempt or judge thread
      after an agy run ended on a 429. None: not asked (such a 429 stays a transient refusal).
    - ``agy_homes``: agy's login homes (``Paths.agy_login_homes``, policy ``[agy]
      login_homes``; owner decision 2026-12-07, §6.3). Each agy attempt or judge holds one
      (``pick_login_home``). None: read from ``paths`` and the policy in force (P1a-DEFAULT
      one home); empty: runs get none and the adapter uses its own default.
    - ``awake``: told every tick whether the Mac must stay awake (owner decision 5;
      production: ``caffeinate``). None: not managed.
    - ``commit_identity``: author of the manager's commits on main; None: the one setup
      stored (``owner_names.load_commit_identity``), read at start (owner decision 4).
    """

    def __init__(
        self,
        paths: Any,
        *,
        clock: Callable[[], float] = time.time,
        adapters: Mapping[str, WorkerAdapter],
        exe_for: Callable[[str], str],
        credential_source: CredentialSource,
        r2_factory: Callable[[HostConfig], R2Backend],
        measure: Callable[[], MacPoint | None],
        footprint: Callable[[Sequence[int]], Mapping[int, int]] | None = None,
        tick_s: float = 1.0,
        serve_socket: bool = True,
        manager_pid: int | None = None,
        identity: IdentityGate | None = None,
        peer_check: PeerCheck | None = None,
        judge_run: Callable[..., proc.RunResult] | None = None,
        attempt_kwargs: Mapping[str, Any] | None = None,
        attempt_timeout_s: float | None = None,
        judge_timeout_s: float = JUDGE_TIMEOUT_S,
        r2_timeout_s: float = R2_TIMEOUT_S,
        source_env: Mapping[str, str] | None = None,
        log: Callable[[str], None] | None = None,
        cli: CliPins | None = None,
        agy_login: Callable[[], AgyLoginResult] | None = None,
        agy_usage: Callable[..., bool | None] | None = None,
        agy_homes: Sequence[Path] | None = None,
        awake: Callable[[bool], None] | None = None,
        commit_identity: CommitIdentity | None = None,
    ) -> None:
        self.paths = paths
        self.clock = clock
        self.adapters = dict(adapters)
        self.exe_for = exe_for
        self.credential_source = credential_source
        self.r2_factory = r2_factory
        self.footprint = footprint
        self.tick_s = float(tick_s)
        self.serve_socket = serve_socket
        self.manager_pid = manager_pid if manager_pid is not None else os.getpid()
        self.identity = identity
        self.peer_check = peer_check
        self.judge_run = judge_run
        self.attempt_kwargs = dict(attempt_kwargs or {})
        self.attempt_timeout_s = attempt_timeout_s
        self.judge_timeout_s = float(judge_timeout_s)
        self.r2_timeout_s = float(r2_timeout_s)
        if source_env is None:
            source_env = {k: os.environ[k] for k in SOURCE_ENV_KEYS if k in os.environ}
        self.source_env = dict(source_env)
        self._log = log or (lambda msg: print(msg, file=sys.stderr, flush=True))
        self.cli = cli
        self.agy_login = agy_login
        self.agy_usage = agy_usage
        self._agy_homes = None if agy_homes is None else tuple(agy_homes)
        #: Login homes the last check found not logged in (``AgyLoginResult.bad_homes``).
        self._agy_bad_homes: frozenset[Path] = frozenset()
        #: Login homes the last finished check looked at (the homes in force when it
        #: started); None before the first. With one of them logged in, a home it did not
        #: look at (added by a policy apply) takes no run until the next check.
        self._agy_checked_homes: frozenset[Path] | None = None
        self._agy_checking_homes: frozenset[Path] = frozenset()
        #: agy offering id -> the login home of the run whose auth_invalid turned it off
        #: (``apply_router_actions``). The next check that finds that home not logged in
        #: while another one is turns it back on: the cause is known and that home takes
        #: no run (``_on_agy_login``). Main thread, memory only.
        self._agy_auth_homes: dict[str, Path] = {}
        self.awake = awake
        self.commit_identity = commit_identity
        #: Manager time of the next CLI follow-up / agy login check (None: not before start).
        self._cli_follow_at: float | None = None
        self._cli_follow_running = False
        self._agy_login_at: float | None = None
        self._agy_login_running = False
        #: An agy run ended in auth_invalid: the next check runs even when no agy offering
        #: is left on (that run turned the last one off). Main thread.
        self._agy_login_forced = False
        #: harness -> run id -> (CLI version, offerings that run's harness_drift turned
        #: off), the latest DRIFT_OFF_KEEP drifts (``apply_router_actions``);
        #: ``on_cli_rollback`` takes them. Main thread.
        self.drift_off: dict[str, dict[str, tuple[str | None, frozenset[str]]]] = {}
        self._cli_judge_again = 0
        self._agy_login_error: str | None = None
        #: What ``awake`` was last told (None: nothing yet).
        self._awake: bool | None = None

        self.places = Places(measure)
        self.canonicals = Canonicals(paths)
        self.config: ControlConfig | None = None
        self.config_error: str | None = MSG_NO_POLICY
        self.bundles: dict[BundleKey, BundleState] = {}
        self.running: dict[str, RunningAttempt] = {}
        #: card id -> the job running for it on a worker thread ("checks", "judge", "merge").
        self.busy: dict[str, str] = {}
        #: card id -> its judge, check or merge job, for stops (§11.2); see SideJob.
        self.side_jobs: dict[str, SideJob] = {}
        #: Login-home seats taken by runs that are neither attempts nor judges (owner ->
        #: (harness, place)), e.g. a free ``agy usage`` call (DN-20, ``login_busy``).
        self.login_seats: dict[str, tuple[str, str]] = {}
        #: card id -> why it waits for a cross-vendor judge (shown as 결정 필요).
        self.judge_waiting: dict[str, str] = {}
        #: card id -> {verify offering id: until} skipped after it gave no usable verdict.
        self.judge_excluded: dict[str, dict[str, float]] = {}
        #: card id -> why a READY card did not start this tick.
        self.waiting_reason: dict[str, str] = {}
        #: repo id -> why its merge queue is stopped (integrity problem, §7.1).
        self.merge_stopped: dict[str, str] = {}
        #: repo id -> card id being merged.
        self.merging: dict[str, str] = {}
        self.baselines: dict[str, dict[object, Baseline]] = {}
        #: The docker host and image id the baselines were measured on (see r2_plan).
        self._baseline_place: tuple[HostConfig, str | None] | None = None
        self._r2_backends: dict[str, R2Backend] = {}
        #: host id -> (why its R2 backend could not be built, when); retried after R2_RETRY_S.
        self.r2_errors: dict[str, tuple[str, float]] = {}

        self.conn: Connection | None = None  # type: ignore[assignment]
        self._q: queue.Queue[Callable[[], None]] = queue.Queue()
        self._human_q: queue.Queue[tuple[Request, PeerContext, Future[Response]]] = queue.Queue()
        self._wake = threading.Event()
        self._threads: set[threading.Thread] = set()
        self._threads_lock = threading.Lock()
        self._lock_fd: int | None = None
        self._server: HumanServer | None = None
        self._main_thread: threading.Thread | None = None
        #: Stops that told the attempts off the main thread and wait in the human queue for
        #: their record (``_stop_off_main``), by request: their scope and target.
        self._stops_waiting: dict[int, tuple[str, str | None]] = {}
        self._stops_waiting_lock = threading.Lock()
        self._stopping = threading.Event()
        self._closed = False
        self._started = False

    # ------------------------------------------------------------------ lifecycle

    def now(self) -> float:
        return float(self.clock())

    def start(self) -> None:
        """Lock, open and migrate the DB, load the applied config, recover, serve the socket."""
        if self._started:
            raise RuntimeError("manager already started")
        if self.serve_socket:
            # Before the lock and the DB: a socket path the OS cannot bind would fail
            # only after recovery ran (SocketPathTooLong, S36).
            check_socket_path(self.paths.human_socket)
        self.paths.ensure()
        self._acquire_lock()
        # The heartbeat file may still hold the previous manager's time; the watchdog
        # prefers it to the lock time, so a fresh one is written before recovery (§2.1).
        self._heartbeat()
        try:
            self.conn = storedb.open_db(self.paths.db)
            storedb.migrate(self.conn)
            self._main_thread = threading.current_thread()
            self._ensure_dirs()
            # Owner decision 4: commits on main carry the name setup stored; read once here,
            # before recovery can settle a merge commit.
            if self.commit_identity is None:
                self.commit_identity = owner_names.load_commit_identity(self.paths)
            self.canonicals.set_identity(self.commit_identity)
            self._load_config()
            self._load_bundles()
            self._recover()
            self.setup_checks_start()  # DN-06 c, DN-10, DN-11, DN-37 (setup_checks.py)
            self._heartbeat()
            with self.conn:
                self.emit(events.Kind.MANAGER_STARTED, events.Level.INFO, payload={"pid": self.manager_pid})
            # The first tick follows the CLIs and checks the agy login (on worker threads).
            self._cli_follow_at = self._agy_login_at = self.now()
            if self.serve_socket:
                self._server = HumanServer(
                    self.paths.human_socket,
                    self.handle,
                    peer_check=self.peer_check
                    or make_peer_check(manager_pid=self.manager_pid, spawned_pgids=self._spawned_pgids),
                    identity=self.identity,
                    on_refusal=self.note_refusal,
                )
                self._server.start()
        except BaseException:
            self._close_resources()
            raise
        self._started = True

    def run_forever(self) -> None:
        """Tick until ``request_shutdown`` (or a signal handler) asks to stop, then shut down."""
        try:
            while not self._stopping.is_set():
                try:
                    self.tick()
                except Exception:  # one broken tick must not end the manager
                    self._log("manager tick failed:\n" + traceback.format_exc())
                self._wake.wait(self.tick_s)
                self._wake.clear()
        finally:
            self.shutdown()

    def request_shutdown(self) -> None:
        """Thread- and signal-safe: the loop ends after the current tick."""
        self._stopping.set()
        self._wake.set()

    def shutdown(self, timeout: float = 30.0) -> None:
        """Stop the running attempts (not counted), wait a bounded time for threads, close."""
        if self._closed:
            return
        self._stopping.set()
        if self.awake is not None and self._awake:
            try:
                self.awake(False)
            except Exception as e:  # the caffeinate helper ends with the manager anyway
                self._log(f"keep-awake release failed: {e!r}")
            self._awake = False
        if self._started and self.conn is not None:
            for ra in list(self.running.values()):
                ra.request_stop(SHUTDOWN, "관리 프로그램 종료")
            # Judges and R2 jobs end too (their results are not applied); the cards keep
            # their state and are dispatched again after the restart (§2.1, §11.2).
            self.stop_side_jobs("all", None, SHUTDOWN, "관리 프로그램 종료")
            deadline = time.monotonic() + timeout
            while self.live_threads() and time.monotonic() < deadline:
                self._drain_results()
                time.sleep(0.02)
            self._drain_results()
            if self.live_threads() or self.running:
                # Start-up recovery ends these attempts (superseded, not counted) and
                # removes their worktrees; their wip refs keep the work (§2.1).
                self._log(
                    f"shutdown: {self.live_threads()} worker threads still busy; attempts left "
                    f"to start-up recovery: {sorted(self.running)[:20]}"
                )
        self._close_resources()

    def _close_resources(self) -> None:
        self._closed = True
        if self._server is not None:
            with contextlib.suppress(Exception):
                self._server.close()
            self._server = None
        if self.conn is not None:
            with contextlib.suppress(Exception):
                self.conn.close()
        self.conn = None
        if self._lock_fd is not None:
            with contextlib.suppress(OSError):
                os.close(self._lock_fd)  # closing releases the flock
            self._lock_fd = None

    def _acquire_lock(self) -> None:
        flags = os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW
        fd = os.open(self.paths.manager_lock, flags, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            os.close(fd)
            raise ManagerLocked(MSG_LOCKED) from None
        os.ftruncate(fd, 0)
        os.write(fd, f"{self.manager_pid}\n".encode())
        self._lock_fd = fd

    def _ensure_dirs(self) -> None:
        for d in (self.tmp_dir, self.paths.state_root / "repos"):
            d.mkdir(mode=0o700, parents=True, exist_ok=True)
        if not self.paths.git_config.exists():
            # P1a-DEFAULT: `orch init` writes it; a manager started without init writes the same file.
            from orch.envbuild import MANAGER_GITCONFIG

            fd = os.open(self.paths.git_config, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write(MANAGER_GITCONFIG)

    @property
    def tmp_dir(self) -> Path:
        return self.paths.state_root / "tmp"

    # ------------------------------------------------------------------ the loop

    def tick(self) -> None:
        """One iteration of the main loop (deterministic for a given clock and queue).

        Each phase runs on its own: one that raises does not keep the later phases from
        running (a broken check dispatch must not stall judges and merges for every
        repo). The first error is raised again at the end of the tick, the others are
        logged. Fail-closed exceptions: without a stop-file check nothing is dispatched,
        and without measurement no new attempt starts.

        P1a-DEFAULT reading of `orch pause` ("새 작업을 내보내지 않음", §11.2, §18): no new
        attempt, judge run or merge starts; the checks of finished attempts go on (no
        LLM run, nothing lands on main) and running jobs end normally.
        """
        if self.conn is None:
            raise RuntimeError("manager not started")
        now = self.now()
        errors: list[tuple[str, BaseException]] = []

        def phase(fn: Callable[..., None], *args: Any) -> bool:
            try:
                fn(*args)
                return True
            except Exception as e:
                errors.append((getattr(fn, "__name__", "phase"), e))
                if self.conn is not None and self.conn.in_transaction:
                    with contextlib.suppress(Exception):
                        self.conn.rollback()
                return False

        self._heartbeat()
        stop_ok = phase(self._check_stop_file)
        phase(self._drain_results)
        phase(self._drain_human)
        measured = phase(self._measure_and_shed, now)
        if self.config is not None and stop_ok:
            phase(self._expire_judge_exclusions, now)
            phase(self._promote_waiting)
            phase(self._r2_places_tick, now)  # DN-19/21/32/13: free R2 checks, under a pause too
            try:
                paused = self.paused()
            except Exception as e:  # cannot tell: hold new judge runs and merges
                errors.append(("paused", e))
                paused = True
            # Finishing work first: a JUDGING card takes the Mac admission gate before a
            # new attempt does, so a READY backlog cannot keep its judge waiting (§17.3).
            if not paused:
                phase(self._dispatch_judges)
            if measured:
                phase(self._schedule)
            phase(self._dispatch_checks)
            if not paused:
                phase(self._dispatch_merges)
        phase(self._cli_tick, now)
        phase(self._setup_tick, now)
        phase(self._keep_awake_tick)
        if errors:
            for name, e in errors[1:]:
                self._log(f"manager tick phase {name} failed:\n" + "".join(traceback.format_exception(e)))
            raise errors[0][1]

    def post(self, callback: Callable[[], None]) -> None:
        """Worker threads hand their result to the main thread (never touch the DB themselves)."""
        self._q.put(callback)
        self._wake.set()

    def _drain_results(self) -> None:
        while True:
            try:
                cb = self._q.get_nowait()
            except queue.Empty:
                return
            try:
                cb()
            except Exception:
                self._log("manager callback failed:\n" + traceback.format_exc())
                if "pytest" in sys.modules:
                    raise

    def _drain_human(self) -> None:
        while True:
            try:
                req, ctx, fut = self._human_q.get_nowait()
            except queue.Empty:
                return
            try:
                if not fut.set_running_or_notify_cancel():
                    continue
                fut.set_result(self._dispatch_op(req, ctx))
            finally:
                # A stop told off the main thread is recorded now, or refused: from here
                # the store says whether it is in force.
                with self._stops_waiting_lock:
                    self._stops_waiting.pop(id(req), None)

    def spawn(self, name: str, fn: Callable[..., None], *args: Any) -> None:
        """Run ``fn(*args)`` on a worker thread; ``fn`` posts its own result callback."""

        def main() -> None:
            try:
                fn(*args)
            except Exception:
                self._log(f"manager thread {name} failed:\n" + traceback.format_exc())
            finally:
                with self._threads_lock:
                    self._threads.discard(threading.current_thread())
                self._wake.set()

        t = threading.Thread(target=main, name=f"orch-{name}", daemon=True)
        with self._threads_lock:
            self._threads.add(t)
        t.start()

    def live_threads(self) -> int:
        with self._threads_lock:
            return sum(1 for t in self._threads if t.is_alive())

    def idle(self) -> bool:
        """No worker thread running and no result waiting (tests poll this)."""
        return self.live_threads() == 0 and self._q.empty()

    def _heartbeat(self) -> None:
        """Touch the heartbeat file; ``orch.manager.watch`` reads its age (§2.1)."""
        try:
            fd = os.open(self.paths.heartbeat, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write(f"{self.manager_pid} {time.time():.0f}\n")
        except OSError as e:
            self._log(f"heartbeat write failed: {e}")

    # ------------------------------------------------------------------ human requests

    def handle(self, request: Request, peer_ctx: PeerContext) -> Response:
        """Handler for the human socket (and tests). Runs the op on the main thread.

        Off the main thread two ops do not wait for a busy main loop: ``status``/``top``
        read the board on their own read-only connection, and ``stop`` tells the
        running attempts to stop at once, then waits at most ``STOP_ANSWER_S`` for the
        main thread to record the stop (a full stop not recorded by then is kept
        durable with the stop-request file, which the main loop records and removes).
        """
        if self._main_thread is None or threading.current_thread() is self._main_thread:
            return self._dispatch_op(request, peer_ctx)
        if request.op in (protocol.Op.STATUS, protocol.Op.TOP):
            return self._view_off_main(request)
        if request.op is protocol.Op.STOP:
            return self._stop_off_main(request, peer_ctx)
        fut = self._submit(request, peer_ctx)
        try:
            return fut.result(timeout=HUMAN_TIMEOUT_S)
        except FutureTimeout:
            if fut.cancel():  # never started: it will not run, a retry is safe
                return fail(request.id, ErrorCode.BUSY, MSG_BUSY)
            # The main thread already runs it and it will complete: a retry would run
            # it twice (e.g. a second goal), so the answer says so.
            return fail(request.id, ErrorCode.BUSY, MSG_STILL_RUNNING)

    def _submit(self, request: Request, peer_ctx: PeerContext) -> Future[Response]:
        fut: Future[Response] = Future()
        self._human_q.put((request, peer_ctx, fut))
        self._wake.set()
        return fut

    def _view_off_main(self, request: Request) -> Response:
        try:
            conn = storedb.open_db(self.paths.db, readonly=True)
        except Exception:
            return fail(request.id, ErrorCode.BUSY, MSG_BUSY)
        try:
            view = render.load_top_view(
                conn,
                now=self.now(),
                places=_retry_copy(self.places.views),
                unapplied_control=self._unapplied_control_from(conn),
                judge_waiting=_retry_copy(lambda: dict(self.judge_waiting)),
            )
            return protocol.ok(request.id, {"view": view.to_dict()})
        except Exception:
            self._log("status view failed:\n" + traceback.format_exc())
            return fail(request.id, ErrorCode.INTERNAL, MSG_INTERNAL)
        finally:
            with contextlib.suppress(Exception):
                conn.close()

    def _stop_off_main(self, request: Request, peer_ctx: PeerContext) -> Response:
        scope, target = request.args.get("scope", "all"), request.args.get("target")
        # In force before any attempt hears of it: a worker that exits before the main loop
        # records the stop keeps its card stopped (``stop_waiting``).
        with self._stops_waiting_lock:
            self._stops_waiting[id(request)] = (scope, target)
        told = self.stop_running(scope, target)
        fut = self._submit(request, peer_ctx)
        try:
            resp = fut.result(timeout=STOP_ANSWER_S)
        except FutureTimeout:
            if scope != "all":
                # The attempts were told; the record follows when the main loop drains.
                return protocol.ok(request.id, {"attempts": told, "pending": True})
            try:
                self._write_stop_file()
            except OSError:
                return fail(request.id, ErrorCode.BUSY, MSG_BUSY)
            return protocol.ok(request.id, {"attempts": told, "pending": True})
        if resp.ok and isinstance(resp.result, Mapping):
            n = resp.result.get("attempts")
            result = {**resp.result, "attempts": max(told, n if isinstance(n, int) else 0)}
            return protocol.ok(request.id, result)
        return resp

    def stop_running(self, scope: str, target: str | None) -> int:
        """Tell the matching running attempts to stop (any thread; only sets events)."""
        kind = {"all": STOP_ALL, "card": STOP_CARD}.get(scope, STOP_ROUTE)
        detail = {"all": "사람이 멈춤", "card": "사람이 카드를 멈춤"}.get(scope, "사람이 offering을 멈춤")
        n = 0
        for ra in _retry_copy(lambda: list(self.running.values())):
            if ra.stop_kind is not None:
                continue
            if (
                scope == "all"
                or (scope == "card" and ra.card_id == target)
                or (scope == "offering" and ra.offering.id == target)
                or (scope == "vendor" and ra.offering.model_vendor == target)
            ):
                ra.request_stop(kind, detail)
                n += 1
        self.stop_side_jobs(scope, target, kind, detail)
        return n

    def stop_side_jobs(self, scope: str, target: str | None, kind: str, detail: str) -> int:
        """Stop the judge, check and merge jobs a stop covers (any thread; only sets
        their stop requests: the judge CLI's group is ended by its own ``proc.run`` and
        an R2 job's container by its backend's cancel)."""
        n = 0
        for job in _retry_copy(lambda: list(self.side_jobs.values())):
            if job.matches(scope, target) and job.request_stop(kind, detail):
                n += 1
        return n

    def side_job(self, card_id: str, kind: str, offering: Offering | None = None) -> SideJob:
        """Register the job about to start for ``card_id`` (main thread). A stop that is
        already in force reaches it at once."""
        job = SideJob(card_id=card_id, kind=kind, offering=offering)
        self.side_jobs[card_id] = job
        if self._stopping.is_set():
            job.request_stop(SHUTDOWN, "관리 프로그램 종료")
        return job

    def side_dropped(self, card_id: str, job: SideJob | None) -> bool:
        """The result of ``job`` must not move the card: the job was stopped, or a full
        stop, a stop of the card or the manager's shutdown is in force (§11.2). The card
        keeps its state and is dispatched again once the stop is lifted.

        P1a-DEFAULT: a result that was complete before the stop arrived is dropped too
        (a judge's verdict is asked again after the resume), so nothing moves under a stop.
        """
        if job is not None and job.stop_kind is not None:
            return True
        return self._stopping.is_set() or self.full_stop() or self.card_stopped(card_id)

    def _write_stop_file(self) -> None:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
        try:
            fd = os.open(self.paths.stop_request, flags, 0o600)
        except FileExistsError:
            return
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(f"stop {time.time():.0f}\n")

    def _dispatch_op(self, req: Request, ctx: PeerContext) -> Response:
        if self.conn is None:
            return fail(req.id, ErrorCode.BUSY, MSG_BUSY)
        if req.op in protocol.ALWAYS_IDENTITY_OPS and not ctx.identity_verified:
            return fail(req.id, ErrorCode.IDENTITY_REQUIRED, "본인 확인이 필요합니다")
        try:
            return self.run_op(req, ctx)
        except Exception:
            self._log(f"op {req.op.value} failed:\n" + traceback.format_exc())
            if self.conn is not None and self.conn.in_transaction:
                with contextlib.suppress(Exception):
                    self.conn.rollback()
            return fail(req.id, ErrorCode.INTERNAL, MSG_INTERNAL)

    def _spawned_pgids(self) -> frozenset[int]:
        """Process groups of the workers the manager started: attempts and judge CLIs
        (both are workers, never a person at the human socket)."""
        attempts = {ra.pgid for ra in _retry_copy(lambda: list(self.running.values())) if ra.pgid}
        judges = {j.pgid for j in _retry_copy(lambda: list(self.side_jobs.values())) if j.pgid}
        return frozenset(attempts | judges)

    # ------------------------------------------------------------------ config and state

    def _load_config(self) -> None:
        """The latest APPLIED snapshot, never the files on disk (§19.2). Adapters that keep
        their own copy of the policy follow every load (``apply_policy_to_adapters``)."""
        try:
            self._load_config_inner()
        finally:
            self.apply_policy_to_adapters()

    def _load_config_inner(self) -> None:
        snap = store.latest_policy_snapshot(self.conn)
        if snap is None:
            self.config, self.config_error = None, MSG_NO_POLICY
            return
        try:
            self.config = parse_control(snap.files)
        except ControlError as e:
            self.config = None
            self.config_error = "반영된 제어 파일을 읽지 못했습니다: " + "; ".join(e.errors)[:300]
            return
        self.config_error = None
        self._r2_backends.clear()
        self.r2_errors.clear()
        self._r2_states().clear()  # DN-19: every place is checked again after an apply
        try:
            self.places.set_mode(Mode(self.config.policy.memory.mode))
        except ValueError:
            self.places.set_mode(Mode.MAX)
        hosts = list(self.config.hosts.values())
        # hosts.toml `[hosts.mac] enabled = false` closes Mac admission (no mac table: on).
        self.places.mac_enabled = all(h.enabled for h in hosts if h.kind == "mac")
        mac_ids = {h.id for h in hosts if h.kind == "mac"}
        on_mac = [h for h in hosts if h.enabled and (h.kind == "docker_local" or h.parent in mac_ids)]
        self.places.vm_size = int(sum((h.memory_gib_hint or MAC_VM_DEFAULT_GIB) * GiB for h in on_mac))

    def _load_bundles(self) -> None:
        """Exhausted limit bundles from the DB. The models of a per-model window are
        kept in kv (``kv_window_models``); without them an entry applies to the whole
        bundle (the safe side)."""
        now = self.now()
        self.bundles.clear()
        for r in self.conn.execute("SELECT limit_owner, window_name, exhausted_until FROM limit_state"):
            until = r["exhausted_until"]
            if until is None or until <= now:
                continue
            key: BundleKey = (r["limit_owner"], r["window_name"] or None)
            models: frozenset[str] = frozenset()
            if key[1] is not None:
                saved = store.kv_get(self.conn, kv_window_models(*key))
                # Only models saved with this very exhaustion (same until) are trusted.
                if isinstance(saved, dict) and saved.get("until") == float(until):
                    models = frozenset(m for m in saved.get("models") or () if isinstance(m, str))
            self.bundles[key] = BundleState(exhausted_until=float(until), models=models)

    def apply_router_actions(
        self,
        offering: Offering,
        classification: Any,
        harness_version: str | None,
        *,
        started_at: float | None = None,
        run_id: str | None = None,
        login_home: Path | None = None,
    ) -> None:
        """``ScheduleMixin.apply_router_actions``, then the models of the owner's windowed
        entries are saved, so a per-model window (§4.4 v3) still blocks only that model
        after a restart. ``login_home``: the agy login home the run used. Inside ``with conn``."""
        super().apply_router_actions(
            offering, classification, harness_version, started_at=started_at, run_id=run_id
        )
        self.claude_auth_invalid_relabel(offering, classification)  # DN-11: the token step turns it on
        if (
            offering.harness == AGY_HARNESS
            and getattr(classification, "outcome", None) is Outcome.AUTH_INVALID
        ):
            if login_home is not None:
                # The run may have landed in a home that is not logged in (not checked yet,
                # or its login lapsed): the forced check below says, per home.
                self._agy_auth_homes[offering.id] = login_home
            # The agy login itself may be gone: check it now (it turns every agy offering off),
            # also when this run turned the last agy offering off.
            self.request_agy_login_check(force=True)
        for (owner, window), st in self.bundles.items():
            if window is None or owner != offering.limit_owner:
                continue
            value = {"until": st.exhausted_until, "models": sorted(st.models)}
            if store.kv_get(self.conn, kv_window_models(owner, window)) != value:
                store.kv_set(self.conn, kv_window_models(owner, window), value, now=self.now())

    def r2_plan(self) -> R2Plan | None:
        """R2 on an enabled docker host of the applied config (§7.1 R2, §17.1).

        Remote hosts (a cloud VM or a personal server) are optional and docker_local on
        the Mac is recommended until P1c (owner decisions 1 and 5, 2026-12-06). When both
        are enabled, an enabled docker_remote host still wins over file order (§17.7);
        the person picks the place by which hosts they enable. A backend that cannot be
        built (bad target, unsafe ssh control dir) gives None, an event and a log line;
        it is tried again after ``R2_RETRY_S``.
        """
        if self.config is None:
            return None
        hosts = sorted(self.config.hosts.values(), key=lambda h: h.kind != "docker_remote")
        for host in hosts:
            if not (host.enabled and host.kind in DOCKER_KINDS):
                continue
            backend = self._r2_backend(host)
            if backend is None:
                continue
            # DN-19/DN-21/DN-32: only a place that passed its readiness check, is not
            # down and has its image's shadow names measured takes R2 jobs.
            place = self.r2_place_ready(host, backend)
            if not place.ready:
                continue
            if (host, place.image_id) != self._baseline_place:
                # §8.1 item 4 compares a candidate with the base run in the same place:
                # another host, kind, target, r2_image or image id (policy apply, a rebuilt
                # image, or the fallback to docker_local) drops every full-test baseline
                # measured on the old one. Jobs still running keep their own (now
                # detached) cache.
                self.baselines.clear()
                self._baseline_place = (host, place.image_id)
            return R2Plan(
                backend=backend,
                image=host.r2_image or "",
                memory_mb=R2_MEMORY_MB,
                cpus=R2_CPUS,
                pids_limit=R2_PIDS,
                timeout_s=self.r2_timeout_s,
                host_id=host.id,
                image_id=place.image_id,
                shadow_names=place.shadow_names,
            )
        return None

    def _r2_backend(self, host: HostConfig) -> R2Backend | None:
        """The host's R2 backend, built once per applied config (None: not buildable now)."""
        backend = self._r2_backends.get(host.id)
        if backend is None:
            failed = self.r2_errors.get(host.id)
            if failed is not None and self.now() - failed[1] < R2_RETRY_S:
                return None
            try:
                backend = self.r2_factory(host)
            except Exception as e:
                self._r2_failed(host, e)
                return None
            self.r2_errors.pop(host.id, None)
            self._r2_backends[host.id] = backend
        return backend

    def _r2_failed(self, host: HostConfig, e: Exception) -> None:
        why = f"{type(e).__name__}: {e}"[:300]
        old = self.r2_errors.get(host.id)
        self.r2_errors[host.id] = (why, self.now())
        if old is not None and old[0] == why:
            return  # same problem again: one event per problem, not per retry
        self._log(f"R2 backend for host {host.id} not built: {why}")
        if self.conn is not None:
            with self.conn:
                self.emit(
                    events.Kind.R2_UNAVAILABLE,
                    events.Level.WARN,
                    subjects={"host": host.id},
                    payload={"reason": why},
                )

    def paused(self) -> bool:
        value = store.kv_get(self.conn, PAUSE_KV_KEY)
        return bool(value)

    def stops(self) -> list[store.Stop]:
        return store.active_stops(self.conn)

    def full_stop(self) -> bool:
        """A full stop is recorded in the DB; only an identity-verified resume lifts it.
        The stop-request file is turned into that record at the start of every tick."""
        return any(s.scope is store.StopScope.ALL for s in self.stops())

    def stop_file_present(self) -> bool:
        """The stop-request file exists as a regular file (never follows a symlink)."""
        try:
            st = os.lstat(self.paths.stop_request)
        except OSError:
            return False
        return stat.S_ISREG(st.st_mode)

    def card_stop_waiting(self, card_id: str) -> bool:
        """A full stop or a stop of ``card_id`` told the attempts off the main thread and
        still waits in the human queue for its record. Other cards and offering/vendor
        stops do not hold ``card_id`` stopped."""
        with self._stops_waiting_lock:
            waiting = list(self._stops_waiting.values())
        return any(scope == "all" or (scope == "card" and target == card_id) for scope, target in waiting)

    def stop_waiting(self, kind: str, card_id: str) -> bool:
        """A person's stop that told the attempts off the main thread and waits in the human
        queue for its record (``_stop_off_main``): for either human stop kind (``STOP_ALL``
        or ``STOP_CARD``), a waiting full stop or a waiting stop of this card holds it
        stopped even if a second stop changed scope. The results are drained before the human
        requests, so a worker that exits at once is finished before its stop is recorded."""
        return kind in (STOP_ALL, STOP_CARD) and self.card_stop_waiting(card_id)

    def card_stopped(self, card_id: str, stops: list[store.Stop] | None = None) -> bool:
        stops = self.stops() if stops is None else stops
        return any(s.scope is store.StopScope.CARD and s.target == card_id for s in stops)

    def reservations(self) -> list[Reservation]:
        """§17.3 reservations: H already holds what a worker grew into, so only
        (peak - measured current) stays reserved. Running judges are workers on the
        Mac too: their expected peaks (``judge:<card>``) count for attempt admission
        and §17.5 shedding, not only for the next judge."""
        res = [
            Reservation(attempt_id=ra.attempt_id, expected_peak=ra.peak, current=ra.current)
            for ra in self.running.values()
        ]
        have = {r.attempt_id for r in res}
        return res + [r for r in self.judge_reservations() if r.attempt_id not in have]

    def merge_backpressure_ko(self, repo_id: str) -> str | None:
        """§12 merge-queue back-pressure for one repo: queued merges x merge time over
        ``policy.merge_queue.backpressure_threshold_min`` -> why new build attempts wait
        (None: no pressure, or turned off with ``backpressure_enabled = false``).

        P1a-DEFAULT: the merge time is the median service time of the repo's last
        ``MERGE_TIME_SAMPLES`` merges (merged_at minus the later of its enqueue time
        and the previous merge), ``MERGE_TIME_PRIOR_S`` until 3 were measured.
        """
        if self.config is None:
            return None
        mq = self.config.policy.merge_queue
        if not mq.backpressure_enabled:
            return None
        queued = self.conn.execute(
            "SELECT COUNT(*) FROM merges WHERE repo_id = ? AND status IN (?, ?)",
            (repo_id, MergeStatus.QUEUED.value, MergeStatus.COMMITTING.value),
        ).fetchone()[0]
        if not queued:
            return None
        rows = self.conn.execute(
            "SELECT enqueued_at, merged_at FROM merges WHERE repo_id = ? AND status = ? "
            "AND merged_at IS NOT NULL ORDER BY merged_at DESC LIMIT ?",
            (repo_id, MergeStatus.MERGED.value, MERGE_TIME_SAMPLES + 1),
        ).fetchall()
        rows = list(reversed(rows))
        times = [
            max(0.0, cur["merged_at"] - max(cur["enqueued_at"], prev["merged_at"]))
            for prev, cur in zip(rows, rows[1:], strict=False)
        ]
        if rows and len(times) < MERGE_TIME_SAMPLES:
            times.insert(0, max(0.0, rows[0]["merged_at"] - rows[0]["enqueued_at"]))
        per = statistics.median(times) if len(times) >= MERGE_TIME_MIN_SAMPLES else MERGE_TIME_PRIOR_S
        wait_s = queued * per
        if wait_s <= mq.backpressure_threshold_min * 60.0:
            return None
        return (
            f"병합 대기열이 밀려 새 build를 잠시 멈춥니다: 대기 {queued}개 × 약 {per / 60:.0f}분 "
            f"> {mq.backpressure_threshold_min}분"
        )

    def canonical(self, repo_id: str) -> Any:
        return self.canonicals.get(self.conn, repo_id)

    # ------------------------------------------------------------------ events

    def emit(
        self,
        kind: events.Kind,
        level: events.Level,
        *,
        subjects: Mapping[str, str | None] | None = None,
        payload: Mapping[str, Any] | None = None,
    ) -> str:
        subj = {k: v for k, v in (subjects or {}).items() if v}
        return events.emit(self.conn, kind, level, subject_ids=subj, payload=payload, now=self.now())

    @staticmethod
    def card_subjects(card: Card, **more: str | None) -> dict[str, str | None]:
        return {
            "card": card.id,
            "goal": card.goal_id,
            "repo": card.repo_id,
            "lineage": card.lineage_id,
            **more,
        }

    # ------------------------------------------------------------------ stops, measurement

    def _check_stop_file(self) -> None:
        """The CLI writes the stop-request file when the socket does not answer (§11.2).

        Seen as a regular file (lstat; a symlink is ignored): the full stop is recorded
        in the DB (add_stop ALL, attempts stopped, an event), then the file is removed.
        From then on only an identity-verified resume lifts the stop; deleting the
        file by hand lifts nothing.
        """
        if not self.stop_file_present():
            return
        if not self.full_stop():
            self.apply_stop_all("정지 요청 파일")
        else:
            self.stop_running("all", None)
        try:
            os.unlink(self.paths.stop_request)
        except FileNotFoundError:
            pass
        except OSError as e:
            self._log(f"stop-request file not removed: {e}")

    def apply_stop_all(self, why: str) -> int:
        with self.conn:
            store.add_stop(self.conn, store.StopScope.ALL, now=self.now())
            self.emit(
                events.Kind.STOPPED,
                events.Level.WARN,
                subjects={"scope": "all"},
                payload={"reason": why, "attempts": len(self.running)},
            )
        n = 0
        for ra in list(self.running.values()):
            if ra.stop_kind is None:
                ra.request_stop(STOP_ALL, why)
                n += 1
        self.stop_side_jobs("all", None, STOP_ALL, why)
        return n

    def _measure_footprints(self) -> None:
        """Measured memory of each running attempt's process tree (§17.2, §17.3 current)."""
        if self.footprint is None:
            return
        by_pgid = {ra.pgid: ra for ra in self.running.values() if ra.pgid}
        if not by_pgid:
            return
        try:
            measured = self.footprint(sorted(by_pgid))
        except Exception as e:  # keep the last values; no value means 0 (all reserved)
            self._log(f"attempt footprint not measured: {e}")
            return
        for pgid, value in measured.items():
            ra = by_pgid.get(pgid)
            if ra is not None and isinstance(value, int) and value >= 0:
                ra.current = value

    def _measure_and_shed(self, now: float) -> None:
        before = self.places.mac.sampled_at
        if self.places.due(now):
            self._measure_footprints()
        state = self.places.sample(now, self.reservations())
        if self.places.mac.sampled_at != before:
            # §5: pressure or overload of the place, not a Mac merely full by reservations.
            under = state is None or state.pressured
            for ra in self.running.values():
                ra.samples += 1
                ra.pressured += int(under)
        if state is None or not state.shed_now:
            return
        cands = [
            ShedCandidate(attempt_id=ra.attempt_id, started_at=ra.started_at)
            for ra in self.running.values()
            if ra.stop_kind is None
        ]
        victim = pick_victim(cands)
        if victim is None:
            return
        ra = self.running[victim.attempt_id]
        ra.request_stop(SHED, "메모리 압박으로 덜어냄")
        self.places.record_shed(now)
        with self.conn:
            self.emit(
                events.Kind.SHED,
                events.Level.WARN,
                subjects={"attempt": ra.attempt_id, "card": ra.card_id, "host": ra.place},
                payload={"stage": state.stage, "reasons": list(state.reasons_ko)[:5]},
            )

    def _expire_judge_exclusions(self, now: float) -> None:
        for card_id in list(self.judge_excluded):
            left = {o: t for o, t in self.judge_excluded[card_id].items() if t > now}
            if left:
                self.judge_excluded[card_id] = left
            else:
                del self.judge_excluded[card_id]

    # ------------------------------------------------------------------ CLI pins, agy login (owner 3, 5)

    def _cli_tick(self, now: float) -> None:
        """Start the CLI follow-up and the agy login check when due (worker threads)."""
        if self._stopping.is_set():
            return
        if (
            self.cli is not None
            and not self._cli_follow_running
            and self._cli_follow_at is not None
            and now >= self._cli_follow_at
        ):
            self._cli_follow_running = True
            try:
                self.spawn("cli-follow", self._cli_follow_job)
            except BaseException:
                self._cli_follow_running = False
                raise
        if (
            self.agy_login is not None
            and not self._agy_login_running
            and self._agy_login_at is not None
            and now >= self._agy_login_at
        ):
            if not self._agy_login_forced and not self._agy_login_wanted():
                self._agy_login_at = now + AGY_LOGIN_EVERY_S
                return
            if self._login_users(MAC_PLACE).get(AGY_HARNESS):
                return  # DN-20: `agy usage` runs in every login home; it waits until none is held
            self._agy_login_running = True
            self._agy_login_forced = False
            self._agy_checking_homes = frozenset(self.agy_homes)
            try:
                self.spawn("agy-login", self._agy_login_job)
            except BaseException:
                self._agy_login_running = False
                raise

    def _cli_follow_job(self) -> None:
        """Worker thread: ``cli.follow_up()``; never touches the DB."""
        assert self.cli is not None
        try:
            results = list(self.cli.follow_up())
        except Exception as e:
            err = e
            self.post(lambda: self._on_cli_follow([], err))
            return
        self.post(lambda: self._on_cli_follow(results, None))

    def _on_cli_follow(self, results: Sequence[Any], err: BaseException | None) -> None:
        """Main thread: a followed version is an event (running attempts keep their own
        copy) and turns that CLI's offerings back on that were off because it could not run
        (``_cli_back_on``); one not followed is an event and a '지금 할 일' item until that
        CLI is followed again. Nothing else changes (the old copy stays current)."""
        self._cli_follow_running = False
        self._cli_follow_at = self.now() + CLI_FOLLOW_EVERY_S
        if err is not None:
            self._log(f"CLI follow-up failed: {err!r}")
            return
        again = False
        for r in results:
            try:
                self._apply_follow_up(r)
                again = again or bool(getattr(r, "judge_again", False))
            except Exception:
                self._log("CLI follow-up result not applied:\n" + traceback.format_exc())
                if self.conn is not None and self.conn.in_transaction:
                    self.conn.rollback()
        if again and self._cli_judge_again < CLI_JUDGE_AGAIN_MAX:
            self._cli_judge_again += 1
            self._cli_follow_at = self.now()  # the PATH file was not judged yet
            return
        self._cli_judge_again = 0
        if self._cli_waiting():
            self._cli_follow_at = self.now() + CLI_STOPPED_RECHECK_S

    def request_cli_follow(self) -> None:
        """Main thread: look at the CLIs on PATH now (next tick)."""
        if self.cli is not None:
            self._cli_follow_at = self.now()

    def _cli_off_reason(self, reason: str) -> bool:
        """Offerings off because their CLI could not run: no copy could be pinned, a
        harness_drift, or the vendor asked for an update. A newer copy pinned answers them."""
        drift_ko = disable_reason_ko(Outcome.HARNESS_DRIFT)
        return reason.startswith((HARNESS_OFF_KO, CLI_UPGRADE_KO)) or (bool(drift_ko) and reason == drift_ko)

    def _cli_waiting(self) -> bool:
        """A CLI that has nothing orch can run: one of its offerings is off for that, or a
        '지금 할 일' item says so."""
        if any(n.kind is NoticeKind.CLI_STOPPED for n in store.list_notices(self.conn)):
            return True
        return any(
            st.disabled and (st.disabled_reason or "").startswith((HARNESS_OFF_KO, CLI_UPGRADE_KO))
            for st in store.list_offerings(self.conn)
        )

    def _cli_stopped(self, harness: str) -> Any | None:
        return store.get_notice(self.conn, store.notice_key(NoticeKind.CLI_STOPPED, harness))

    def _set_cli_stopped(self, harness: str, text_ko: str, args: dict[str, Any]) -> None:
        """Inside ``with conn``: the '지금 할 일' item of a CLI orch cannot run now (§4.7)."""
        key = store.notice_key(NoticeKind.CLI_STOPPED, harness)
        store.set_notice(
            self.conn,
            key,
            kind=NoticeKind.CLI_STOPPED,
            text_ko=text_ko,
            level="high",
            target_id=harness,
            args=args,
            now=self.now(),
        )

    def _cli_recovered(self, r: Any) -> bool:
        """A follow-up result that answers the CLI_STOPPED item of its harness: another
        version was pinned, or the one stopped was pinned again (``accept``)."""
        if str(r.action) == "promoted":
            return True
        notice = self._cli_stopped(str(r.harness))
        if notice is None:
            return False
        version, at = notice.args.get("version"), notice.args.get("pinned_at")
        cur, cur_at = getattr(r, "current", None), getattr(r, "current_at", None)
        if cur is None or version is None:
            return False
        return cur != version or (at is not None and cur_at is not None and cur_at != at)

    def _cli_back_on(self, harness: str, reason: str) -> list[str]:
        """Inside ``with conn``: another copy of ``harness``'s CLI is pinned. Its offerings
        that were off because the CLI could not run come back on (a leaked one stays off),
        the CLI_STOPPED item goes, and the drifts kept for a rollback are dropped."""
        back = self.offerings_back_on(harness, self._cli_off_reason, reason)
        store.clear_notice(self.conn, store.notice_key(NoticeKind.CLI_STOPPED, harness))
        self.drift_off.pop(harness, None)
        return back

    def _apply_follow_up(self, r: Any) -> None:
        harness, action = str(r.harness), str(r.action)
        payload = {"about": "cli_version", **r.as_dict()}
        back: list[str] = []
        with self.conn:
            if self._cli_recovered(r):
                why = r.message_ko or f"{harness} {r.current or r.to_version} 고정"
                back = self._cli_back_on(harness, why)
            if action == "promoted":
                self.emit(KIND_CLI_VERSION, events.Level.INFO, payload={**payload, "offerings": back})
                self._set_cli_refused(harness, None)
            elif action == "refused":
                # Each PATH file is refused once (orch.cliver), so the person is asked now even
                # when its version could not be read (version None).
                rec = {
                    "version": str(r.to_version) if r.to_version else None,
                    "current": r.from_version,
                    "reason": _problems_ko(r.problems, r.message_ko),
                    "since": self.now(),
                }
                self.emit(KIND_CLI_VERSION, events.Level.WARN, payload={**payload, "offerings": back})
                self._set_cli_refused(harness, rec)
            else:
                if back:
                    self.emit(KIND_CLI_VERSION, events.Level.INFO, payload={**payload, "offerings": back})
                rec = store.kv_get(self.conn, CLI_REFUSED_KV)
                asked = rec.get(harness) if isinstance(rec, dict) else None
                now_used = isinstance(asked, dict) and asked.get("version") is not None
                now_used = now_used and asked.get("version") == getattr(r, "current", None)
                if (r.to_version is not None and r.to_version == r.from_version) or now_used:
                    # PATH is back on the pinned version, or the version not followed is the
                    # one pinned now (the person accepted it): nothing left to ask
                    self._set_cli_refused(harness, None)
        if back and harness == AGY_HARNESS:
            self.request_agy_login_check()  # owner decision 5: agy offerings back on
        if action == "promoted" or r.message_ko:
            self._log(r.message_ko or f"{harness} {r.to_version} followed")

    def _set_cli_refused(self, harness: str, rec: dict[str, Any] | None) -> None:
        """Inside ``with conn``: the '지금 할 일' record of a CLI version not followed."""
        cur = store.kv_get(self.conn, CLI_REFUSED_KV)
        cur = dict(cur) if isinstance(cur, dict) else {}
        if rec is None and harness not in cur:
            return
        if rec is None:
            del cur[harness]
        else:
            cur[harness] = rec
        store.kv_set(self.conn, CLI_REFUSED_KV, cur, now=self.now())

    def note_cli_run(
        self,
        harness: str,
        exe: str,
        *,
        launched: bool,
        stopped: bool,
        drift: bool,
        reason: str = "harness_drift",
        codes: Sequence[str] = (),
        card: str | None = None,
        upgrade: bool = False,
    ) -> Any:
        """Worker thread: one finished run of the pinned ``exe`` (owner decision 3). Only a
        run that launched the CLI and was not stopped counts. Returns the rollback to apply
        on the main thread (``on_cli_rollback``), else None."""
        if self.cli is None or not launched or stopped:
            return None
        try:
            return self.cli.note_attempt(
                harness, exe, drift=drift, reason=reason, codes=tuple(codes), card=card, upgrade=upgrade
            )
        except Exception as e:  # probation bookkeeping never fails the run
            self._log(f"CLI probation of {harness} not recorded: {e!r}")
            return None

    def on_cli_rollback(self, rb: Any, *, run_id: str | None = None) -> None:
        """Main thread: a CLI version drifted (§4.7, owner decision 2026-12-08).

        - Rolled back: the offerings that the drifts of that version turned off (this run,
          named by ``run_id``, and other runs of the same version) come back on with the
          working version; the card of the run went back to READY (harness_drift is not
          a strike) and runs again. One event.
        - ``again``: the version was no longer the one launched; what this run's drift
          turned off comes back on, quietly.
        - Nothing to go back to: the offerings stay off, a HIGH event and a '지금 할 일'
          item (CLI_STOPPED); the next version followed answers it.

        An offering already off before those drifts (an earlier drift, the person) stays
        off; a leaked one stays off. ``upgrade``: the pinned version the vendor refused (its
        run had no init event to say it) goes into the CLI_STOPPED item, so pinning that
        version again (``accept``) answers it too."""
        harness = str(rb.harness)
        if getattr(rb, "upgrade", False):
            self._cli_upgrade_pinned(harness, rb)
            return
        drift_ko = disable_reason_ko(Outcome.HARNESS_DRIFT)
        again = bool(getattr(rb, "again", False))
        runs = self.drift_off.get(harness, {})
        only: set[str] = set()
        if run_id is not None and run_id in runs:
            only |= runs.pop(run_id)[1]
        if rb.rolled_back and rb.from_version is not None:
            for rid in [k for k, (v, _) in runs.items() if v == rb.from_version]:
                only |= runs.pop(rid)[1]
        if not runs:
            self.drift_off.pop(harness, None)
        stopped = self._cli_stopped(harness)
        if again and stopped is not None and stopped.args.get("version") == rb.to_version:
            only = set()  # the version that runs next drifted with nothing to go back to
        back: list[str] = []
        with self.conn:
            if (rb.rolled_back or again) and rb.to_version is not None and drift_ko is not None and only:
                back = self.offerings_back_on(harness, lambda r: r == drift_ko, str(rb.message_ko), only=only)
            if again and getattr(rb, "previous_dropped", False):
                self.emit(
                    KIND_CLI_VERSION,
                    events.Level.WARN,
                    payload={"about": "cli_previous_dropped", **rb.as_dict(), "offerings": back},
                )
            elif again:
                pass
            elif rb.to_version is None:
                text = (
                    f"{harness} {rb.from_version or ''} 버전에 이상이 생겼는데(harness_drift) 되돌아갈 "
                    "버전이 없어 이 CLI를 멈췄습니다. 다른 CLI는 계속 돕니다"
                )
                at = getattr(rb, "pinned_at", None)
                args = {"version": rb.from_version, "pinned_at": at, "why": "drift"}
                self._set_cli_stopped(harness, text, args)
                self.request_cli_follow()
            else:
                store.clear_notice(self.conn, store.notice_key(NoticeKind.CLI_STOPPED, harness))
            if not again:
                level = events.Level.WARN if rb.to_version is not None else events.Level.HIGH
                self.emit(
                    KIND_CLI_VERSION,
                    level,
                    payload={"about": "cli_rollback", **rb.as_dict(), "offerings": back},
                )
        if back and harness == AGY_HARNESS:
            self.request_agy_login_check()  # owner decision 5: agy offerings back on
        if not again or back or rb.message_ko:
            self._log(str(rb.message_ko) or f"{harness} {rb.from_version} rolled back")

    def _cli_upgrade_pinned(self, harness: str, rb: Any) -> None:
        """Main thread: the store named the pinned version a forced update refused
        (``on_cli_rollback`` with ``upgrade``); the CLI_STOPPED item of that run gets it."""
        notice = self._cli_stopped(harness)
        if notice is None or notice.args.get("why") != "upgrade" or rb.from_version is None:
            return
        version = str(rb.from_version)
        if notice.args.get("version") not in (None, version):
            return  # the item is about another run's version
        text = f"{harness} 제조사가 새 버전을 요구해 이 CLI를 멈췄습니다({version}). 다른 CLI는 계속 돕니다"
        args = {**notice.args, "version": version, "pinned_at": getattr(rb, "pinned_at", None)}
        with self.conn:
            self._set_cli_stopped(harness, text, args)
        self._log(str(rb.message_ko) or f"{harness} {version}: upgrade required")

    def on_cli_upgrade(self, offering: Offering, version: str | None, reason: str) -> None:
        """Inside ``with conn``: the vendor no longer accepts this CLI version (§4.7; the
        CLI asked for an update, ``Classification.cli_upgrade``). A run of any offering of
        that harness would fail the same way, so they all go off (other CLIs keep running;
        a leaked one keeps its reason), the CLI on PATH is looked at now and every
        CLI_STOPPED_RECHECK_S, and the person sees a '지금 할 일' item until a newer
        version is followed (``_cli_back_on``). Not a drift: no rollback."""
        harness = offering.harness
        why = f"{CLI_UPGRADE_KO}: {strip_controls(reason)[:200]}"[:300]
        for st in store.list_offerings(self.conn):
            if st.offering.harness != harness or st.disabled:
                continue
            store.disable_offering(self.conn, st.offering.id, why, now=self.now())
            self.emit(
                events.Kind.OFFERING_DISABLED,
                events.Level.WARN,
                subjects={"offering": st.offering.id},
                payload={"reason": why, "code": pc.CLI_UPGRADE_REQUIRED},
            )
        text = (
            f"{harness} 제조사가 새 버전을 요구해 이 CLI를 멈췄습니다({version or '버전 모름'}). "
            "다른 CLI는 계속 돕니다"
        )
        args = {"version": version, "pinned_at": None, "why": "upgrade", "code": pc.CLI_UPGRADE_REQUIRED}
        self._set_cli_stopped(harness, text, args)
        self.emit(
            KIND_CLI_VERSION,
            events.Level.HIGH,
            payload={"about": "cli_upgrade", "harness": harness, "version": version, "reason": why},
        )
        self.request_cli_follow()

    def offerings_back_on(
        self,
        harness: str,
        why_off: Callable[[str], bool],
        reason: str,
        *,
        only: Collection[str] | None = None,
    ) -> list[str]:
        """Inside ``with conn``: turn on the offerings of ``harness`` (among ``only`` when
        given) that are off for a reason ``why_off`` accepts. One turned off after a
        credential leak stays off: only the person turns it on, with identity (§0 H)."""
        back: list[str] = []
        for st in store.list_offerings(self.conn):
            o = st.offering
            if o.harness != harness or not st.disabled or not why_off(st.disabled_reason or ""):
                continue
            if only is not None and o.id not in only:
                continue
            if self._leak_disabled(o.id, st):
                continue
            store.enable_offering(self.conn, o.id, now=self.now())
            self.emit(
                events.Kind.OFFERING_ENABLED,
                events.Level.INFO,
                subjects={"offering": o.id},
                payload={"reason": reason[:300]},
            )
            back.append(o.id)
        return back

    # ------------------------------------------------------------------ login seats (DN-20)

    def _login_users(self, place: str) -> dict[str, int]:
        """harness -> runs at ``place`` that hold a login seat now: attempts, judges (on the
        Mac in P1a) and ``login_seats``."""
        users: dict[str, int] = {}

        def add(harness: str) -> None:
            users[harness] = users.get(harness, 0) + 1

        for ra in self.running.values():
            if ra.place == place:
                add(ra.offering.harness)
        for job in self.side_jobs.values():
            if job.kind == "judge" and job.offering is not None and place == MAC_PLACE:
                add(job.offering.harness)
        for harness, where in self.login_seats.values():
            if where == place:
                add(harness)
        return users

    @property
    def agy_homes(self) -> tuple[Path, ...]:
        """agy's login homes (``Paths.agy_login_homes``) for the policy in force: ``[agy]
        login_homes``, P1a-DEFAULT 1 before a policy is loaded. Any thread."""
        if self._agy_homes is not None:
            return self._agy_homes
        homes_for = getattr(self.paths, "agy_login_homes", None)
        if homes_for is None:
            return ()
        config = self.config
        count = config.policy.agy.login_homes if config is not None else AGY_LOGIN_HOMES_DEFAULT
        return tuple(homes_for(count))

    def _usable_login_homes(self) -> tuple[Path, ...]:
        """agy login homes a run may be placed in: configured, made (``home_ready``), not
        known logged out, and, once a check found one logged in, looked at by a check. All
        of them when none is left (the agy offerings are off then anyway)."""
        checked = self._agy_checked_homes or frozenset()
        known_good = any(h not in self._agy_bad_homes for h in checked)
        good = tuple(
            h
            for h in self.agy_homes
            if h not in self._agy_bad_homes and agyhome.home_ready(h) and (not known_good or h in checked)
        )
        return good or self.agy_homes

    def login_busy(self, place: str = MAC_PLACE) -> set[str]:
        """Harnesses whose login homes at ``place`` are all taken (§4.3 item 2): a CLI whose
        capability says ``per_home`` runs one process per login home at a time
        (``router.login_seat_limit``); agy has one seat per usable login home
        (``agy_homes``, owner decision 2026-12-07), any other per_home CLI one. Counted from
        what runs now (``_login_users``), so every end path, a setup failure or a restart
        included, frees the seat with the run; the agy login check holds every agy home.
        Main thread."""
        users = self._login_users(place)
        busy = set()
        if self._agy_login_running and place == MAC_PLACE:
            busy.add(AGY_HARNESS)
        for harness, n in users.items():
            cap = getattr(self.adapters.get(harness), "capability", None)
            limit = login_seat_limit(getattr(cap, "auth_concurrency", ""))
            if limit is not None and harness == AGY_HARNESS and place == MAC_PLACE and self.agy_homes:
                limit *= len(self._usable_login_homes())
            if limit is not None and n >= limit:
                busy.add(harness)
        return busy

    def pick_login_home(self, harness: str, place: str = MAC_PLACE) -> Path | None:
        """The login home a new ``harness`` run at ``place`` takes: the first usable agy home
        no running attempt or judge holds. None for another CLI, with no homes configured,
        or when every usable home is held (``login_busy`` keeps the router from that)."""
        if harness != AGY_HARNESS or place != MAC_PLACE or not self.agy_homes:
            return None
        held = {ra.login_home for ra in self.running.values() if ra.login_home is not None}
        held |= {j.login_home for j in self.side_jobs.values() if j.login_home is not None}
        return next((h for h in self._usable_login_homes() if h not in held), None)

    def agy_usage_in(self, home: Path | None) -> Callable[[str], bool | None] | None:
        """``agy_usage`` for a run in ``home`` (DN-12): model -> quota left there."""
        probe = self.agy_usage
        if probe is None:
            return None
        if home is None:
            return probe
        return lambda model: probe(model, home)

    def take_login_seat(self, owner: str, harness: str, place: str = MAC_PLACE) -> bool:
        """Take a seat for a run that is neither an attempt nor a judge (e.g. a free
        ``agy usage`` call); False when the home is taken. ``release_login_seat`` on every
        end path. Main thread."""
        if harness in self.login_busy(place):
            return False
        self.login_seats[owner] = (harness, place)
        return True

    def release_login_seat(self, owner: str) -> None:
        self.login_seats.pop(owner, None)

    def request_agy_login_check(self, *, force: bool = False) -> None:
        """Check the agy login on the next tick (an agy offering was turned on, or an agy
        run ended in auth_invalid: ``force``, checked even with no agy offering on). A
        request that arrives while a check runs is kept for the next tick. Main thread."""
        self._agy_login_forced = self._agy_login_forced or force
        if self._agy_login_at is not None:
            self._agy_login_at = min(self._agy_login_at, self.now())

    def _agy_login_wanted(self) -> bool:
        """An agy offering is on, one is off for the login, or the login is known missing."""
        for st in store.list_offerings(self.conn):
            if st.offering.harness != AGY_HARNESS:
                continue
            if not st.disabled or (st.disabled_reason or "").startswith(AGY_LOGIN_OFF_KO):
                return True
        return isinstance(store.kv_get(self.conn, AGY_LOGIN_KV), dict)

    def _agy_login_job(self) -> None:
        """Worker thread: ``agy_login()``; never touches the DB."""
        assert self.agy_login is not None
        try:
            res = self.agy_login()
        except Exception as e:
            res = AgyLoginResult("error", f"확인 중 오류({type(e).__name__})")
        self.post(lambda: self._on_agy_login(res))

    def _on_agy_login(self, res: AgyLoginResult) -> None:
        """Main thread (owner decision 5). Not logged in: every agy offering goes off like
        after auth_invalid, with a HIGH event and a '지금 할 일' item; checked again every
        AGY_LOGIN_RECHECK_S. Logged in: the item goes and the offerings the check turned
        off come back on. Could not tell: an INFO event, nothing turned off."""
        self._agy_login_running = False
        now = self.now()
        reason = " ".join(clean_text(res.reason_ko or "").split())[:160]
        needed = isinstance(store.kv_get(self.conn, AGY_LOGIN_KV), dict)
        about = {"about": "agy_login", "state": res.state}
        was_bad = self._agy_bad_homes
        if res.state in ("auth", "ok"):
            self._agy_bad_homes = frozenset(res.bad_homes)
            self._agy_checked_homes = self._agy_checking_homes
        if res.state == "auth":
            self._agy_login_error = None
            why = f"{AGY_LOGIN_OFF_KO}: {reason}" if reason else AGY_LOGIN_OFF_KO
            self._agy_auth_homes.clear()
            with self.conn:
                off = self._agy_offerings_off(why[:300])
                self._agy_auth_invalid_relabel(why[:300])
                if not needed:
                    store.kv_set(self.conn, AGY_LOGIN_KV, {"reason": reason, "since": now}, now=now)
                    self.emit(
                        KIND_AGY_LOGIN,
                        events.Level.HIGH,
                        payload={**about, "reason": reason, "offerings": off},
                    )
            self._agy_login_at = now + AGY_LOGIN_RECHECK_S
        elif res.state == "ok":
            self._agy_login_error = None
            with self.conn:
                back = self.offerings_back_on(
                    AGY_HARNESS, lambda r: r.startswith(AGY_LOGIN_OFF_KO), AGY_LOGIN_OK_KO
                )
                # An auth_invalid from a run in a home this check found not logged in has
                # that home as its cause, and that home now takes no run: its offering
                # comes back on. One from a logged-in home stays off (another cause).
                auth_ko = disable_reason_ko(Outcome.AUTH_INVALID)
                from_bad = {o for o, h in self._agy_auth_homes.items() if h in res.bad_homes}
                if from_bad and auth_ko is not None:
                    back += self.offerings_back_on(
                        AGY_HARNESS, lambda r: r == auth_ko, AGY_LOGIN_OK_KO, only=from_bad
                    )
                if not self._agy_login_forced:  # no newer auth_invalid waits for a check
                    self._agy_auth_homes.clear()
                else:
                    for o in from_bad:
                        self._agy_auth_homes.pop(o, None)
                if needed:
                    store.kv_set(self.conn, AGY_LOGIN_KV, None, now=now)
                if needed or back:
                    self.emit(KIND_AGY_LOGIN, events.Level.INFO, payload={**about, "offerings": back})
                if res.bad_homes and res.bad_homes != was_bad:
                    # The person's to-do for the homes that take no run: log them in.
                    self.emit(
                        KIND_AGY_LOGIN,
                        events.Level.WARN,
                        payload={
                            **about,
                            "reason": reason,
                            "not_logged_in": sorted(h.name for h in res.bad_homes),
                            "todo": agyhome.LOGIN_TODO_KO,
                        },
                    )
            self._agy_login_at = now + AGY_LOGIN_EVERY_S
        else:
            if reason != self._agy_login_error:  # one event per new problem, not per retry
                self._agy_login_error = reason
                with self.conn:
                    self.emit(KIND_AGY_LOGIN, events.Level.INFO, payload={**about, "reason": reason})
            self._agy_login_at = now + (AGY_LOGIN_RECHECK_S if needed else AGY_LOGIN_EVERY_S)
        if self._agy_login_forced:  # an auth_invalid arrived while this check ran
            self._agy_login_at = now

    def _agy_auth_invalid_relabel(self, why: str) -> None:
        """Inside ``with conn``: agy offerings an auth_invalid run turned off now carry the
        login reason, so a later check that finds the login fine turns them back on with
        the rest. A leaked one is left alone (it stays off until the person turns it on).
        The 'ok' branch accepts the auth_invalid reason itself only for a run whose login
        home that check found not logged in (that home then takes no run): an auth_invalid
        with another cause while the login is fine would turn on, fail and turn off again."""
        auth_ko = disable_reason_ko(Outcome.AUTH_INVALID)
        if auth_ko is None:
            return
        for st in store.list_offerings(self.conn):
            o = st.offering
            if o.harness != AGY_HARNESS or not st.disabled or st.disabled_reason != auth_ko:
                continue
            if self._leak_disabled(o.id, st):
                continue
            store.disable_offering(self.conn, o.id, why, now=self.now())

    def _agy_offerings_off(self, reason: str) -> list[str]:
        """Inside ``with conn``: turn off every agy offering that is on (as auth_invalid
        does for one), each with a HIGH event."""
        off: list[str] = []
        for st in store.list_offerings(self.conn):
            if st.offering.harness != AGY_HARNESS or st.disabled:
                continue
            store.disable_offering(self.conn, st.offering.id, reason, now=self.now())
            self.emit(
                events.Kind.OFFERING_DISABLED,
                events.Level.HIGH,
                subjects={"offering": st.offering.id},
                payload={"reason": reason},
            )
            off.append(st.offering.id)
        return off

    # ------------------------------------------------------------------ refusals, keeping awake (owner 2, 5)

    def note_refusal(self, rec: Refusal) -> None:
        """The human socket refused or limited a request (owner decision 2; any thread):
        recorded as an event on the main thread. The server already rate-limits these."""
        self.post(lambda: self._record_refusal(rec))

    def _record_refusal(self, rec: Refusal) -> None:
        if self.conn is None:
            return
        level = events.Level.WARN if rec.denied else events.Level.INFO
        with self.conn:
            self.emit(KIND_PEER_REFUSED, level, payload={"about": "peer_refused", **rec.payload()})

    def awake_needed(self) -> bool:
        """Owner decision 5: the Mac stays awake while any card is unfinished and not
        waiting on the person.

        Running attempts and judge, check and merge jobs count, and so do cards that move
        by themselves: ready ones (a backoff or a limit reset ahead too), checking,
        judging and queued ones. Held, stopped and finished cards do not, and neither do
        cards waiting on the person: everything under a full stop, ready, queued and
        judging cards under a pause, a judge waiting for the person's decision, a ready
        card no offering can run without the person (``person_waits``) and R2 work with
        no docker host on.
        """
        if self.running or self.side_jobs:
            return True
        if self.config is None or self.full_stop() or self.stop_file_present():
            return False
        paused = self.paused()
        no_r2 = not any(h.enabled and h.kind in DOCKER_KINDS for h in self.config.hosts.values())
        stopped_cards = {s.target for s in self.stops() if s.scope is store.StopScope.CARD}
        person = self.person_waits()
        marks = ", ".join("?" for _ in AWAKE_STATES)
        rows = self.conn.execute(
            f"SELECT id, state FROM cards WHERE state IN ({marks})", [s.value for s in AWAKE_STATES]
        )
        for r in rows:
            cid, state = r["id"], CardState(r["state"])
            if cid in stopped_cards:
                continue
            if paused and state in (CardState.READY, CardState.QUEUED, CardState.JUDGING):
                continue
            if state is CardState.JUDGING and cid in self.judge_waiting:
                continue
            if state is CardState.READY and cid in person:
                continue
            if no_r2 and (state in R2_STATES or state is CardState.READY):
                continue  # DN-19: a ready card waits for a docker host too
            return True
        return False

    def _keep_awake_tick(self) -> None:
        if self.awake is None:
            return
        want = False if self._stopping.is_set() else self.awake_needed()
        if want != self._awake:
            self._log("keep the Mac awake" if want else "the Mac may sleep: no card moves without the person")
        self._awake = want
        self.awake(want)


#: ``orch.cliver`` puts the case of a refusal in the detail of a detection code.
_REMOVED_SINCE = re.compile(r"^removed since (\S+): (.+)$")


def _cli_problem_ko(p: Any) -> str:
    """One problem of a CLI version not followed, for the person (the code when unknown)."""
    code, detail = str(getattr(p, "code", p)), str(getattr(p, "detail", "") or "")
    if code == pc.MISSING_FLAGS:
        m = _REMOVED_SINCE.match(detail)
        if m:
            return f"{m[1]}에 있던 플래그가 없음: {m[2]}"
        return f"필요한 플래그가 없음: {detail}" if detail else "필요한 플래그가 없음"
    if code == pc.VERSION_OUT_OF_RANGE:
        if " rejected: " in detail:
            return f"전에 거부한 버전({detail.split(' rejected: ', 1)[1]})"
        return "시험한 범위 밖의 버전"
    if code == pc.VERSION_UNPARSABLE:
        return "버전을 읽지 못함"
    return f"{code}: {detail}" if detail else code


def _problems_ko(problems: Sequence[Any], fallback: str) -> str:
    """Short reason of a CLI version not followed (owner decision 3): what the free checks
    found, in Korean where orch knows the case."""
    text = "; ".join(_cli_problem_ko(p) for p in problems[:3]) or fallback
    return " ".join(clean_text(text).split())[:300]


def kv_window_models(limit_owner: str, window: str) -> str:
    """kv key: the models of a per-model limit window and the exhaustion they belong to."""
    return f"limit_models:{limit_owner}:{window}"


def _retry_copy[T](fn: Callable[[], T]) -> T:
    """Copy main-thread state from another thread; a dict resized mid-copy is retried."""
    for _ in range(20):
        try:
            return fn()
        except RuntimeError:
            continue
    return fn()
