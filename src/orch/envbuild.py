"""Allowlisted worker environment (DESIGN §7.2).

Workers never inherit the manager's environment. They get PATH, locale, a
per-attempt TMPDIR and empty HOME, the manager's git config, and exactly one
credential added by the adapter.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path

#: Keys copied from the manager environment when present. Nothing else is.
PASSTHROUGH_KEYS = ("PATH", "LANG", "LC_ALL", "LC_CTYPE")

#: Never present in a worker environment, whatever the adapter adds.
ALWAYS_REMOVED = frozenset({"SSH_AUTH_SOCK", "SSH_AGENT_PID", "GIT_ASKPASS", "SSH_ASKPASS"})

DEFAULT_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"


def base_worker_env(
    *,
    source_env: Mapping[str, str],
    home: Path,
    tmpdir: Path,
    git_config_global: Path,
) -> dict[str, str]:
    """Return the shared part of every worker environment.

    ``GIT_CONFIG_NOSYSTEM=1`` is added on top of the design's list: Apple's git
    ships a system config with ``credential.helper=osxkeychain``, which would
    hand the user's git credentials to a worker.

    P1a-DEFAULT: ``PYTHONDONTWRITEBYTECODE=1`` too. A worker that runs the
    tests in its work tree would otherwise leave ``__pycache__/*.pyc`` there,
    which the §8.1 hijack rule fails. A worker can unset it; the collector
    also leaves untracked ``__pycache__`` bytecode out (gitops.collect_tree).
    """
    env = {k: source_env[k] for k in PASSTHROUGH_KEYS if source_env.get(k)}
    env.setdefault("PATH", DEFAULT_PATH)
    env.update(
        {
            "HOME": str(home),
            "TMPDIR": str(tmpdir),
            "GIT_CONFIG_GLOBAL": str(git_config_global),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "PYTHONDONTWRITEBYTECODE": "1",
        }
    )
    return env


def finalize(env: Mapping[str, str]) -> dict[str, str]:
    """Drop keys that must never reach a worker. Call last."""
    return {k: v for k, v in env.items() if k not in ALWAYS_REMOVED}


MANAGER_GITCONFIG = """\
# Written by agent-orchestrator. Workers use this file as GIT_CONFIG_GLOBAL.
# No credential.helper on purpose (DESIGN 7.2).
[core]
\thooksPath = /dev/null
\tfsmonitor = false
[credential]
\thelper =
"""
