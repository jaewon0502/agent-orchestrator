"""Counts the git processes the frozen Python reference starts (PORTING.md O5).

A pytest plugin: it wraps ``orch.gitops.Git._spawn``, the one place every git process of
the manager starts, and writes each call's test, subcommand and the first ``orch`` caller
outside ``orch.gitops`` to a JSON file. Nothing else changes, so the tests run as they do
without it.

Run from the repository root (``out.json`` is where the calls go):

    GITCOUNT_OUT=out.json PYTHONPATH=crates/orch-engine/tests/measure \\
        python3 -m pytest -q -p git_calls -p no:cacheprovider tests/test_manager_flow.py \\
        -k "chore_goal_runs_to_done or five_cards_merge"
    python3 crates/orch-engine/tests/measure/git_calls.py out.json

The second line prints the totals per test and per stage. The two tests differ by three
chore cards, so the difference divided by three is the cost of one card that passes on
its first attempt, without the fixed setup.
"""

from __future__ import annotations

import collections
import json
import os
import sys
import threading
from typing import Any

LOCK = threading.Lock()
CALLS: list[dict[str, Any]] = []

STAGES = (
    ("merge", ("orch.mergeq", "orch.manager.merging")),
    ("attempt", ("orch.attempt", "orch.manager.schedule")),
    ("checks", ("orch.pipeline", "orch.manager.checking", "orch.manager.r2places")),
    ("judge", ("orch.manager.judging", "orch.judge")),
    ("acceptance", ("orch.acceptance",)),
)


def _caller() -> str:
    f = sys._getframe(2)
    while f is not None:
        mod = f.f_globals.get("__name__", "")
        if mod.startswith("orch.") and mod != "orch.gitops":
            return f"{mod}.{f.f_code.co_name}"
        f = f.f_back
    return "?"


def _subcommand(argv: list[str]) -> str:
    i = 1
    while i < len(argv) and argv[i].startswith("-"):
        i += 2 if argv[i] == "-c" else 1
    return argv[i] if i < len(argv) else "?"


def stage(caller: str) -> str:
    for name, prefixes in STAGES:
        if caller.startswith(prefixes):
            return name
    return "setup"


try:
    import pytest
except ImportError:  # the report below needs no pytest
    pytest = None

if pytest is not None:

    @pytest.fixture(autouse=True)
    def _count_git(request: Any, monkeypatch: Any) -> Any:
        from orch import gitops

        real = gitops.Git._spawn

        def spawn(self: Any, argv: list[str], env: dict[str, str], **kw: Any) -> Any:
            with LOCK:
                CALLS.append({"test": request.node.name, "sub": _subcommand(argv), "by": _caller()})
            return real(self, argv, env, **kw)

        monkeypatch.setattr(gitops.Git, "_spawn", spawn)
        yield

    def pytest_sessionfinish(session: Any, exitstatus: Any) -> None:
        with open(os.environ["GITCOUNT_OUT"], "w") as f:
            json.dump(CALLS, f)


def report(path: str) -> None:
    with open(path) as f:
        calls = json.load(f)
    for test in sorted({c["test"] for c in calls}):
        mine = [c for c in calls if c["test"] == test]
        stages = collections.Counter(stage(c["by"]) for c in mine)
        subs = collections.Counter(c["sub"] for c in mine)
        print(f"{test}: {len(mine)} git processes")
        print("  by stage:", dict(stages.most_common()))
        print("  by subcommand:", dict(subs.most_common(8)))


if __name__ == "__main__":
    report(sys.argv[1])
