import os
import sys
from pathlib import Path

import pytest

from orch.paths import CONFIG_ENV, STATE_ENV

_REPO = Path(__file__).resolve().parents[1]
_CRATES_INPUTS = ".github/python-suite-crates-inputs.txt"
_CRATES = os.path.join(_REPO, "crates")
_LISTED = frozenset(
    os.path.join(_REPO, *line.strip().split("/"))
    for line in (_REPO / _CRATES_INPUTS).read_text(encoding="utf-8").splitlines()
    if line.strip() and not line.startswith("#")
)


def _refuse_unlisted_crates_reads(event, args):
    """CI skips this suite on a pull request that changes only crates/ files it does not read
    (xtask/src/python_suite.rs), so a read of one that is not listed has to fail here. Sees
    this process's opens and directory listings, not a child's, and not a bare stat."""
    if event not in ("open", "os.listdir", "os.scandir"):
        return
    if not isinstance(args[0], (str, bytes, os.PathLike)):  # a file descriptor, or None
        return
    try:
        path = os.path.abspath(os.fsdecode(args[0]))
    except OSError:  # a relative path in a removed working directory: not in the repository
        return
    if (path == _CRATES or path.startswith(_CRATES + os.sep)) and path not in _LISTED:
        raise RuntimeError(f"{path} is not listed in {_CRATES_INPUTS}: add it there")


sys.addaudithook(_refuse_unlisted_crates_reads)


def pytest_collection_modifyitems(config, items):
    for item in items:
        if "macos" in item.keywords and sys.platform != "darwin":
            item.add_marker(pytest.mark.skip(reason="needs macOS"))
        if "linux" in item.keywords and not sys.platform.startswith("linux"):
            item.add_marker(pytest.mark.skip(reason="needs Linux"))


@pytest.fixture(autouse=True)
def _no_real_orch_state(monkeypatch, tmp_path_factory):
    """No test reads or writes the person's real orch state or control files.

    ``Paths.default()`` (and so the manager, the watchdog, the CLI context, the P0
    checks' cliver store, and any child process that inherits this environment)
    resolves under a fresh per-test directory instead of ``~/.config`` and
    ``~/.local/state/agent-orchestrator`` (in particular ``cli/``, orch's pinned CLI
    copies). Tests that set these variables themselves, or pass their own environment,
    still win.
    """
    root = tmp_path_factory.mktemp("orch-default")
    monkeypatch.setenv(CONFIG_ENV, str(root / "config"))
    monkeypatch.setenv(STATE_ENV, str(root / "state"))
