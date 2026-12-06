"""The `orch` command (DESIGN §2.1, §11.2, §18, §18.1, §19.3).

The person types two commands:

- ``orch``: the setup guide the first time (``setup``), then the home screen
  (``home``). With a sentence (``orch "L42 보류 풀어"``) it is handled like the input
  box, then exits. Without a controlling terminal it prints the status summary.
- ``orch stop``: an immediate full stop, no screen, no model (``backend.request_stop``).

Every other subcommand is internal (``commands``): the home screen offers the same
actions, scripts and tests call them, and ``orch --help`` does not list them.

Layout: ``commands`` (argv, internal commands), ``home`` (screen state machine),
``setup`` (first-run guide), ``backend`` (socket + read-only DB + stop-request file),
``term`` (raw-mode ANSI terminal, key decoding), ``fmt`` (cleaned Korean text),
``inputs`` (paths and files the person names), ``context`` (injectables).
"""

from __future__ import annotations

import os
import sys
from collections.abc import Sequence

from .commands import run
from .context import Context

__all__ = ["main", "run"]


def main(argv: Sequence[str] | None = None) -> int:
    """Console entry point (``orch = "orch.cli:main"``)."""
    ctx = Context.default()
    try:
        return run(sys.argv[1:] if argv is None else argv, ctx)
    except KeyboardInterrupt:
        ctx.err.write("\n그만뒀습니다.\n")
        return 130
    except BrokenPipeError:
        # `orch status | head`: the reader left; do not print a traceback at exit.
        devnull = os.open(os.devnull, os.O_WRONLY)
        os.dup2(devnull, sys.stdout.fileno())
        return 1
