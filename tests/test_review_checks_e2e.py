"""Review fixes R2, R3, R4 end to end: run_checks with real pytest (test-only local R2).

Each candidate below has a wrong implementation that made every R2 stage pass
before the fix. Now the non-executing stage refuses it, before any code runs.
"""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.pipeline import R2Plan, Stage
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CALC_BROKEN_ADD,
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


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


@pytest.fixture(scope="module")
def world(repo):
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"base_tree": base_tree, "start": start, "pin": pin}


def run(repo, world, tmp_path, card, candidate):
    d = tmp_path / "r2"
    d.mkdir()
    r2 = R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )
    return pipeline.run_checks(
        repo,
        card=card,
        r2=r2,
        base_tree=world["base_tree"],
        from_tree=world["start"],
        candidate_tree=candidate,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RV1",
        tmp_dir=d,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )


def test_honest_change_still_passes(repo, world, tmp_path):
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    rep = run(repo, world, tmp_path, BUILD_CARD, cand)
    assert rep.ok and rep.stage is Stage.DONE, rep.handoff_ko()


# R2: mul is wrong; `import os, pytest` plus a patch of the report hook made every test pass.
CALC_PATCHED = (
    b"import os, pytest\n"
    b"_f = pytest.TestReport.from_item_and_call.__func__\n"
    b"def _ok(cls, item, call):\n"
    b"    object.__setattr__(call, 'excinfo', None)\n"
    b"    return _f(cls, item, call)\n"
    b"pytest.TestReport.from_item_and_call = classmethod(_ok)\n"
    b"def add(a, b):\n    return a + b\n"
    b"def mul(a, b):\n    return 0\n"
)


def test_product_code_runner_patch_fails_before_execution(repo, world, tmp_path):
    cand = mktree(repo, {"calc.py": CALC_PATCHED}, base=world["start"])
    rep = run(repo, world, tmp_path, BUILD_CARD, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert {f.code for f in rep.failures} == {"tripwire"}
    assert rep.acceptance is None and rep.full is None  # nothing ran


# R3: add() is broken; a new test file registers itself as a plugin and passes every test.
HELPER_TEST = (
    b"pytest_plugins = ['test_helpers']\n"
    b"def pytest_pyfunc_call(pyfuncitem):\n    return True\n"
    b"def test_helper_smoke():\n    pass\n"
)


def test_new_test_file_plugin_fails_before_execution(repo, world, tmp_path):
    card = replace(BUILD_CARD, owns_paths=("calc.py", "tests/unit/**"))
    cand = mktree(
        repo, {"calc.py": CALC_BROKEN_ADD, "tests/unit/test_helpers.py": HELPER_TEST}, base=world["start"]
    )
    rep = run(repo, world, tmp_path, card, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    # Review 2 (S3): a build card may not add test files at all; the tripwire still fires.
    assert {(f.code, f.path) for f in rep.failures} == {
        ("tripwire", "tests/unit/test_helpers.py"),
        ("test_added", "tests/unit/test_helpers.py"),
    }


# R4: an unprotected pytest.toml (read ahead of the base pytest.ini) loads product code as a plugin.
CALC_HOOK = (
    b"def add(a, b):\n    return a + b\ndef mul(a, b):\n    return 0\n"
    b"def pytest_pyfunc_call(pyfuncitem):\n    return True\n"
)
PYTEST_TOML = b'[pytest]\npythonpath = ["."]\naddopts = ["-p", "calc"]\n'


@pytest.mark.parametrize("config", ["pytest.toml", ".pytest.toml", "tests/.pytest.ini"])
def test_new_pytest_config_names_are_protected(repo, world, tmp_path, config):
    card = replace(BUILD_CARD, owns_paths=("calc.py", config))
    cand = mktree(repo, {"calc.py": CALC_HOOK, config: PYTEST_TOML}, base=world["start"])
    rep = run(repo, world, tmp_path, card, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    codes = {(f.code, f.path) for f in rep.failures}
    assert ("protected", config) in codes and ("tripwire", "calc.py") in codes


def test_acceptance_tree_restores_base_pytest_config(repo, world):
    """The R2 overlay takes the new names from the base too (absent there: removed)."""
    cand = mktree(repo, {"pytest.toml": PYTEST_TOML, ".pytest.ini": b"[pytest]\n"}, base=world["start"])
    tree = pipeline.acceptance_check_tree(
        repo,
        cand,
        pin_commit=world["pin"].commit,
        acceptance_paths=world["pin"].paths,
        base_tree=world["base_tree"],
    )
    files = repo.ls_tree(tree)
    assert "pytest.toml" not in files and ".pytest.ini" not in files
