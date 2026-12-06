import sys

import pytest

from orch.paths import CONFIG_ENV, STATE_ENV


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
