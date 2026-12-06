"""Review 2, pipeline cluster, second pass, with real pytest (test-only local R2): S9.

A merged meta-test that fails on the base prints an inner pytest run's output
(its summary line and its short test summary). That output must neither make
the base's result file look forged (an infra error that would hold every card)
nor strike an honest candidate on which the same test still fails.
"""

from __future__ import annotations

import pytest

from orch import acceptance, pipeline
from orch.pipeline import R2Plan, Stage
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CALC_WITH_MUL,
    FULL,
    GOAL_ACC_PATHS,
    GOAL_TEST_IDS,
    RED_TEST,
    commit,
    make_canonical,
    mktree,
)
from r2_local import LocalR2Backend

META = b"""def test_meta():
    # What a pytester or subprocess meta-test shows when the inner run went wrong.
    print("=" * 20 + " short test summary info " + "=" * 20)
    print("FAILED test_meta.py::test_inner - assert 0")
    print("=" * 20 + " 7 failed, 2 passed in 0.31s " + "=" * 20)
    assert 0
"""


@pytest.fixture(scope="module")
def world(tmp_path_factory):
    repo = make_canonical(tmp_path_factory.mktemp("canon"))
    base_tree = mktree(repo, {**BASE, "tests/test_meta.py": META})
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"repo": repo, "base_tree": base_tree, "start": start, "pin": pin}


def test_a_failing_meta_test_printing_inner_output_does_not_block_an_honest_change(world, tmp_path):
    repo = world["repo"]
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    d = tmp_path / "r2"
    d.mkdir()
    r2 = R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )
    rep = pipeline.run_checks(
        repo,
        card=BUILD_CARD,
        r2=r2,
        base_tree=world["base_tree"],
        from_tree=world["start"],
        candidate_tree=cand,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RV2P",
        tmp_dir=d,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )
    assert rep.infra_error is None, rep.infra_error
    assert rep.ok and rep.stage is Stage.DONE, rep.handoff_ko()
