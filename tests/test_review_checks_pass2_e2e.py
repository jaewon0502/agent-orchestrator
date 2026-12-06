"""Second review pass, end to end with real pytest (test-only local R2): R3 and R2.

R3: a test file a build card adds ran in the same pytest process as the full
test and could patch the runner or the tests' modules in ways no static rule
sees. Pass 2 left it out of the tree §8.1 items 3-4 run on; review 2 (S3)
refuses it at nonexec, since a dropped file still reached main unrun.
R2: a coding cookie made the manager's parse fail while Python imports the
file; the runner patch in it then passed every stage.
"""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.model import DoneCriterion, Expect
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

HELPER = "tests/unit/test_helpers.py"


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
        job_id="RW2",
        tmp_dir=d,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )


OWNS_TESTS = replace(BUILD_CARD, owns_paths=("calc.py", "tests/unit/**"))
SMOKE = b"\n\ndef test_helper_smoke():\n    pass\n"

# Each patches the runner or the test module from a new test file; none names pytest's
# attributes in a form the static rules read.
VARIANTS = {
    "sys_modules": b"import sys\nsys.modules['_pytest.python'].Function.runtest = lambda self: None\n",
    "monkeypatch_string": (
        b"import pytest\npytest.MonkeyPatch().setattr('_pytest.python.Function.runtest', lambda self: None)\n"
    ),
    "rebind_test_module": b"import sys\nsys.modules['test_calc'].add = lambda a, b: a + b\n",
    "importlib": (
        b"import importlib\nimportlib.import_module('_pytest.python').Function.runtest = lambda self: None\n"
    ),
}


@pytest.mark.parametrize("name", sorted(VARIANTS))
def test_new_test_file_cannot_hide_a_regression(repo, world, tmp_path, name):
    cand = mktree(repo, {"calc.py": CALC_BROKEN_ADD, HELPER: VARIANTS[name] + SMOKE}, base=world["start"])
    rep = run(repo, world, tmp_path, OWNS_TESTS, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC, rep.summary_for_judge()
    assert ("test_added", HELPER) in {(f.code, f.path) for f in rep.failures}
    assert rep.acceptance is None and rep.full is None  # nothing ran


def test_new_test_file_cannot_pass_a_whole_suite_criterion(repo, world, tmp_path):
    """A criterion that collects everything ran the helper next to the acceptance tests."""
    crit = DoneCriterion(runner="pytest", argv=("pytest", "-q"), expect=Expect(tests_min=2))
    card = replace(OWNS_TESTS, done_criteria=(crit,))
    wrong_mul = b"def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return 0\n"
    cand = mktree(repo, {"calc.py": wrong_mul, HELPER: VARIANTS["sys_modules"] + SMOKE}, base=world["start"])
    rep = run(repo, world, tmp_path, card, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC, rep.summary_for_judge()
    assert rep.acceptance is None


def test_ordinary_new_tests_are_refused_before_anything_runs(repo, world, tmp_path):
    extra = b"from calc import mul\n\n\ndef test_mul_extra():\n    assert mul(3, 3) == 9\n"
    new = "tests/unit/test_mul_extra.py"
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL, new: extra}, base=world["start"])
    rep = run(repo, world, tmp_path, OWNS_TESTS, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC, rep.handoff_ko()
    assert {(f.code, f.path) for f in rep.failures} == {("test_added", new)}
    assert "test 카드" in rep.handoff_ko()


def test_without_new_test_files_keeps_base_pin_and_product_files(repo, world):
    cand = mktree(
        repo,
        {
            "calc.py": CALC_WITH_MUL,
            "src/new_mod.py": b"x = 1\n",
            HELPER: SMOKE,
            "tests/test_calc.py": b"# x\n",
        },
        base=world["start"],
    )
    tree, dropped = pipeline.without_new_test_files(
        repo, cand, base_tree=world["base_tree"], keep=world["pin"].paths
    )
    assert dropped == (HELPER,)
    paths = set(repo.ls_tree(tree))
    assert {"calc.py", "src/new_mod.py", "tests/test_calc.py", "tests/acceptance/test_mul.py"} <= paths
    assert HELPER not in paths
    same, none = pipeline.without_new_test_files(
        repo, world["start"], base_tree=world["base_tree"], keep=ACC_PATHS
    )
    assert none == () and same == repo.tree_of(world["start"])


# ---------------------------------------------------------------------------
# R2: the bytes are parsed as Python reads them; an unparsable product file fails

LATIN1_PATCH = (
    b"# -*- coding: latin-1 -*-\n"
    b"caf\xe9 = 1\n"
    b"from \\\npytest import TestReport as T\n"
    b"_f = T.from_item_and_call.__func__\n"
    b"def _ok(cls, item, call):\n"
    b"    object.__setattr__(call, 'excinfo', None)\n"
    b"    return _f(cls, item, call)\n"
    b"T.from_item_and_call = classmethod(_ok)\n"
    b"def add(a, b):\n    return a + b\ndef mul(a, b):\n    return 0\n"
)


def test_latin1_cookie_cannot_hide_a_runner_patch(repo, world, tmp_path):
    cand = mktree(repo, {"calc.py": LATIN1_PATCH}, base=world["start"])
    rep = run(repo, world, tmp_path, BUILD_CARD, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC, rep.summary_for_judge()
    assert {f.code for f in rep.failures} == {"tripwire"}


def test_unparsable_product_file_fails_nonexec(repo, world, tmp_path):
    # Stand-in for syntax newer than the manager's Python (R2 may run a newer one).
    src = (
        b"from \\\npytest import TestReport as T\n"
        b"T.from_item_and_call = 1\n"
        b"def mul(a, b) -> :\n    return 0\n"
    )
    cand = mktree(repo, {"calc.py": src}, base=world["start"])
    rep = run(repo, world, tmp_path, BUILD_CARD, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert [(f.code, f.path, f.line) for f in rep.failures] == [("python_unparsable", "calc.py", 4)]
