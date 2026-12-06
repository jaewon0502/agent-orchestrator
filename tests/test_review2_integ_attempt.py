"""Review round 2, integration fixer: attempt-level requests (S18/S19 follow-up, S31 hardening)."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters.claude import ClaudeAdapter
from orch.attempt import POLICY_START_REASON, SNAPSHOT_FAILED_REASON, WORK_TREE_REFUSED_REASON
from orch.gitops import CollectError, WorkTreeRefused
from orch.types import Outcome, Problem
from test_attempt import Env, init_line, result_line
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def env(tmp_path: Path) -> Env:
    return Env(tmp_path)


def _refuse_collect(env: Env, exc: Exception) -> None:
    def collect_tree(*a, **kw):
        raise exc

    env.canonical.collect_tree = collect_tree  # type: ignore[method-assign]


# --------------------------------------------------------------------------- S18/S19 follow-up


def test_a_refused_work_tree_is_a_counted_failure_and_the_tree_stays(env: Env) -> None:
    """A tree the worker left that cannot be collected as it is (WorkTreeRefused) is the
    worker's failure: counted, so the card does not burn INFRA_HOLD_AFTER paid reruns."""
    env.fake([init_line(env.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})
    _refuse_collect(env, WorkTreeRefused("too many files to collect: 200001 > 200000"))
    res = env.run()
    assert res.outcome is Outcome.TASK_FAIL and res.counts_as_failure
    assert res.reason.startswith(WORK_TREE_REFUSED_REASON) and "too many files" in res.reason
    assert res.result_tree is None
    assert (env.worktree / "src" / "new.py").exists()  # kept for a person


def test_other_collect_errors_stay_transient(env: Env) -> None:
    """A listing timeout or a path that kept changing can pass on a retry: not counted."""
    env.fake([init_line(env.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})
    _refuse_collect(env, CollectError("untracked file listing timed out"))
    res = env.run()
    assert res.outcome is Outcome.TRANSIENT and not res.counts_as_failure
    assert res.reason == SNAPSHOT_FAILED_REASON
    assert (env.worktree / "src" / "new.py").exists()


# --------------------------------------------------------------------------- S31 hardening


class CreditsRefusingAdapter(ClaudeAdapter):
    """Stands in for agy's precheck after a policy apply turned the credits off."""

    def precheck(self, launch):
        return [Problem(code=pc.G1_CREDITS_ENABLED, detail="policy allow_google_ai_credits is off")]


def test_a_credits_refusal_after_a_policy_change_is_not_harness_drift(env: Env) -> None:
    env.fake([init_line(env.worktree), result_line()])
    res = env.run(adapter=CreditsRefusingAdapter(protected_dirs=(env.paths.config_root,)))
    assert not res.spawned
    assert res.outcome is Outcome.TRANSIENT and not res.counts_as_failure
    assert res.classification is not None and res.classification.outcome is Outcome.TRANSIENT
    assert res.reason.startswith(POLICY_START_REASON)


class MixedRefusingAdapter(ClaudeAdapter):
    def precheck(self, launch):
        return [
            Problem(code=pc.G1_CREDITS_ENABLED, detail="off"),
            Problem(code="flag_bare", detail="test"),
        ]


def test_a_credits_refusal_with_another_problem_stays_harness_drift(env: Env) -> None:
    env.fake([init_line(env.worktree), result_line()])
    res = env.run(adapter=MixedRefusingAdapter(protected_dirs=(env.paths.config_root,)))
    assert not res.spawned and res.outcome is Outcome.HARNESS_DRIFT


# --------------------------------------------------------------------------- S31/S36 defense in depth


def test_a_directly_built_manager_takes_credits_from_the_applied_policy() -> None:
    """Manager.start loads the applied policy into the agy adapter itself, not only
    ``orch.manager.__main__`` (callers that build a Manager directly)."""
    import shutil
    import tempfile

    from test_manager_fakes import World
    from test_review2_prod_runtime import _g1_codes, _set_credits

    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="oc"))
    w = World(root)
    try:
        first = w.start()
        _set_credits(w, True)
        w.apply(first)
        first.shutdown(timeout=30)
        second = w.start()
        assert second.adapters["agy"].allow_google_ai_credits is True
        assert _g1_codes(second.adapters["agy"]) == []
    finally:
        w.close()
        shutil.rmtree(root, ignore_errors=True)


def test_manager_start_refuses_a_long_socket_path_before_the_lock(tmp_path: Path) -> None:
    from orch.human.server import SocketPathTooLong
    from orch.paths import Paths
    from test_manager_fakes import World

    w = World(tmp_path / "w")
    try:
        root = tmp_path / ("홈" * 25)
        w.paths = Paths(config_root=root / "c", state_root=root / "s")
        m = w.manager(serve_socket=True)
        with pytest.raises(SocketPathTooLong):
            m.start()
        assert not w.paths.state_root.exists()
    finally:
        w.close()
