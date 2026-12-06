"""Everything the CLI touches outside itself, in one injectable object.

Tests build a :class:`Context` with fakes: their own Paths (short /tmp roots),
string buffers for output, a fake ``interactive``, a fake client factory and
fake runners. Nothing here runs claude or agy; ``run_attached`` runs only the
``security`` argv of ``creds.keychain_add_argv`` and ``launchd_run`` only
``/bin/launchctl``, both after the person chose so.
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

from orch import launchd
from orch.human.client import DevTty, HumanClient, TtyIO, open_tty
from orch.paths import Paths

from .backend import CALL_TIMEOUT_S, Backend, ClientLike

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

    @classmethod
    def default(cls) -> Context:
        return cls(paths=Paths.default())

    def client(self, timeout: float = CALL_TIMEOUT_S, tty: TtyIO | None = None) -> ClientLike:
        if self.client_factory is not None:
            return self.client_factory(timeout, tty)
        return HumanClient(self.paths.human_socket, tty=tty, timeout=timeout)

    def backend(self, tty: TtyIO | None = None) -> Backend:
        return Backend(self.paths, lambda t: self.client(t, tty), clock=self.clock)

    def start_manager(self, paths: Paths) -> int:
        return launchd.start_detached(paths, python=self.python, popen=self.popen, environ=self.environ)

    def install_launchd(self, paths: Paths) -> launchd.InstallReport:
        return launchd.install(
            paths, python=self.python, run=self.launchd_run, agents_dir=self.agents_dir, environ=self.environ
        )
