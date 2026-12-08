"""Everything the CLI touches outside itself, in one injectable object.

Tests build a :class:`Context` with fakes: their own Paths (short /tmp roots),
string buffers for output, a fake ``interactive``, a fake client factory and
fake runners. Nothing here runs claude or agy; ``run_attached`` runs only the
``security`` argv of ``creds.keychain_add_argv`` and ``launchd_run`` only
``/bin/launchctl`` plus the free import check of the job python
(``launchd.IMPORT_CHECK_CODE``), both after the person chose so.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, TextIO

from orch import launchd, peercheck
from orch.human.client import DevTty, HumanClient, TtyIO, open_tty
from orch.paths import Paths
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict, ProcRow

from .backend import CALL_TIMEOUT_S, Backend, ClientLike, own_agent_cli

__all__ = ["Context", "default_interactive", "run_attached"]


def default_interactive() -> bool:
    """A controlling terminal and a terminal on stdin and stdout.

    P1a-DEFAULT: `orch | cat` or `orch < file` count as "no terminal" (§2.1, §18.1):
    they get the status summary, never the screen.
    """
    try:
        if not (sys.stdin.isatty() and sys.stdout.isatty()):
            return False
    except (AttributeError, ValueError):
        return False
    tty = open_tty()
    if tty is None:
        return False
    tty.close()
    return True


def run_attached(argv: Sequence[str]) -> int:
    """Run ``argv`` with this terminal attached (stdin/stdout/stderr inherited).

    Used for ``security add-generic-password ... -w`` only: security asks for the
    token itself, so it never passes through orch. Fixed PATH, no timeout (the
    person is typing).
    """
    env = {"PATH": "/usr/bin:/bin", "LANG": os.environ.get("LANG", "en_US.UTF-8")}
    return subprocess.run(list(argv), check=False, env=env).returncode


@dataclass
class Context:
    paths: Paths
    out: TextIO = field(default_factory=lambda: sys.stdout)
    err: TextIO = field(default_factory=lambda: sys.stderr)
    clock: Callable[[], float] = time.time
    sleep: Callable[[float], None] = time.sleep
    cwd: Callable[[], str] = os.getcwd
    interactive: Callable[[], bool] = default_interactive
    open_tty: Callable[[], DevTty | None] = open_tty
    #: (timeout, tty) -> client. Default: HumanClient on paths.human_socket.
    client_factory: Callable[[float, TtyIO | None], ClientLike] | None = None
    run_attached: Callable[[Sequence[str]], int] = run_attached
    launchd_run: Callable[..., Any] = subprocess.run
    popen: Callable[..., Any] = subprocess.Popen
    python: str = sys.executable
    environ: Mapping[str, str] = field(default_factory=lambda: dict(os.environ))
    agents_dir: Path | None = None
    #: The process table for the CLI's checks of its own terminal (owner decision 2).
    #: None: one ``ps`` (:func:`orch.peercheck.process_table`).
    process_table: Callable[[], Mapping[int, ProcRow]] | None = None
    #: DN-28: the home screen asks launchd (``launchctl print``) whether the agents are
    #: loaded. Off unless set (``default`` sets it on macOS), so tests never run launchctl.
    check_launchd: bool = False

    @classmethod
    def default(cls) -> Context:
        return cls(paths=Paths.default(), check_launchd=sys.platform == "darwin")

    def client(self, timeout: float = CALL_TIMEOUT_S, tty: TtyIO | None = None) -> ClientLike:
        if self.client_factory is not None:
            return self.client_factory(timeout, tty)
        return HumanClient(self.paths.human_socket, tty=tty, timeout=timeout)

    def own_table(self) -> Mapping[int, ProcRow]:
        """Raises :class:`orch.peercheck.ProcessTableError` when ``ps`` fails."""
        return self.process_table() if self.process_table is not None else peercheck.process_table()

    def backend(self, tty: TtyIO | None = None) -> Backend:
        return Backend(
            self.paths,
            lambda t: self.client(t, tty),
            clock=self.clock,
            own_agent=lambda: own_agent_cli(self.own_table),
        )

    def own_verdict(self) -> PeerVerdict:
        """This process as the manager's human-socket check would see it (§2.1, owner
        decision 2), for steps the CLI runs on its own (the setup guide, the Claude token,
        starting the manager). Fails closed: deny when the process table cannot be read."""
        try:
            table = self.own_table()
        except Exception as e:
            return PeerVerdict(PeerLevel.DENY, (f"process_table_unavailable:{type(e).__name__}",))
        uid = os.geteuid()
        # manager_pid -1: no manager is above a CLI the person typed.
        return peercheck.check_human_peer(
            PeerIdentity(pid=os.getpid(), uid=uid), table=table, my_uid=uid, manager_pid=-1
        )

    def start_manager(self, paths: Paths) -> int:
        return launchd.start_detached(paths, python=self.python, popen=self.popen, environ=self.environ)

    def launchd_loaded(self, paths: Paths) -> bool | None:
        """Both agents loaded (DN-28); None when not checked here or it cannot tell."""
        if not self.check_launchd:
            return None
        try:
            return all(launchd.status(run=self.launchd_run, paths=paths).values())
        except launchd.LaunchdError:
            return None

    def uninstall_launchd(self, paths: Paths) -> launchd.InstallReport:
        """Boot out both agents and remove their plists (the settings' 상주 작업 지우기)."""
        return launchd.uninstall(paths, run=self.launchd_run, agents_dir=self.agents_dir)

    def install_launchd(self, paths: Paths, *, label_prefix: str) -> launchd.InstallReport:
        """LaunchAgents with ``label_prefix`` (owner decision 4): always the prefix the setup
        guide showed and stored, never the stored-or-library default."""
        return launchd.install(
            paths,
            python=self.python,
            run=self.launchd_run,
            agents_dir=self.agents_dir,
            environ=self.environ,
            label_prefix=label_prefix,
        )
