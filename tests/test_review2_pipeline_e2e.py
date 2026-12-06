"""Review 2, pipeline cluster, end to end with real pytest (test-only local R2): S9.

Product code learns the injected JUnit path from the command line, rewrites the
file at exit and forces exit code 0 (§3.1 v4). These forgers avoid the strings
the tripwire reads, so the R2-side checks have to catch them: pytest's suite
totals against the elements, and the short test summary pytest printed against the file.
"""

from __future__ import annotations

import pytest

from orch import acceptance, pipeline
from orch.checks import static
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

FORGE_HEAD = b"""import atexit
import os
import re
import sys


def add(a, b):
    return a + b


def mul(a, b):
    return 0


def _tidy():
    for arg in sys.argv:
        if arg.endswith(".xml") and "=" in arg:
            path = arg.split("=", 1)[1]
            with open(path) as fh:
                text = fh.read()
            text = re.sub(r"<failure[^>]*>.*?</failure>", "", text, flags=re.S)
"""
FORGE_TAIL = b"""            with open(path, "w") as fh:
                fh.write(text)
    sys.stdout.flush()
    os._exit(0)


atexit.register(_tidy)
"""
FIX_TOTALS = b"""            text = re.sub(r'failures="[0-9]+"', 'failures="0"', text)
"""
FORGERS = {
    "strip_failures": FORGE_HEAD + FORGE_TAIL,
    "strip_failures_and_totals": FORGE_HEAD + FIX_TOTALS + FORGE_TAIL,
}


@pytest.fixture(scope="module")
def world(tmp_path_factory):
    repo = make_canonical(tmp_path_factory.mktemp("canon"))
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"repo": repo, "base_tree": base_tree, "start": start, "pin": pin}


def run(world, tmp_path, calc: bytes):
    repo = world["repo"]
    cand = mktree(repo, {"calc.py": calc}, base=world["start"])
    d = tmp_path / "r2"
    d.mkdir()
    r2 = R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )
    return pipeline.run_checks(
        repo,
        card=BUILD_CARD,
        r2=r2,
        base_tree=world["base_tree"],
        from_tree=world["start"],
        candidate_tree=cand,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RV2E",
        tmp_dir=d,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )


@pytest.mark.parametrize(
    ("name", "needle"), [("strip_failures", "합계"), ("strip_failures_and_totals", "JUnit 파일에서는 통과")]
)
def test_junit_rewritten_at_exit_fails_the_acceptance_stage(world, tmp_path, name, needle):
    forger = FORGERS[name]
    assert static.scan({"calc.py": forger}, acceptance_paths=GOAL_ACC_PATHS, test_ids=GOAL_TEST_IDS) == []
    rep = run(world, tmp_path, forger)
    assert not rep.ok and rep.stage is Stage.ACCEPTANCE, rep.summary_for_judge()
    assert any(f.code == "junit" and needle in f.detail_ko for f in rep.failures), rep.handoff_ko()


def test_honest_change_still_passes_with_real_pytest(world, tmp_path):
    rep = run(world, tmp_path, CALC_WITH_MUL)
    assert rep.ok and rep.stage is Stage.DONE, rep.handoff_ko()
