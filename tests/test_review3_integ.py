"""Review round 3, integration fixes (units): T8 test roots, T14 shortfall, placement."""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import pipeline
from orch.checks import is_test_file
from orch.checks.junit import CaseResult, CaseStatus, JUnitReport
from orch.model import CardKind, DoneCriterion, Expect
from pipeline_fixtures import ACC_PATHS, BASE, BUILD_CARD, make_canonical, mktree


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


# ---------------------------------------------------------------------------
# T8: a product package named test (a framework's test client) outside testpaths

CLIENT = b"class Client:\n    def get(self, url):\n        return url\n"


def _codes(repo, ini: bytes, files: dict[str, bytes], owns=("src/**",)) -> set[tuple[str, str | None]]:
    base = mktree(
        repo, {**BASE, "pytest.ini": ini, "src/myfw/__init__.py": b"", "tests/helpers.py": b"X = 1\n"}
    )
    to = mktree(repo, files, base=base)
    card = replace(BUILD_CARD, kind=CardKind.BUILD, owns_paths=(*owns,))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    return {(f.code, f.path) for f in ne.failures}


TESTPATHS = b"[pytest]\npythonpath = .\ntestpaths = tests\n"


def test_product_package_named_test_outside_testpaths_is_product_code(repo) -> None:
    assert _codes(repo, TESTPATHS, {"src/myfw/test/client.py": CLIENT}) == set()
    assert _codes(repo, TESTPATHS, {"src/myfw/tests/__init__.py": b""}) == set()


@pytest.mark.parametrize(
    "ini",
    [
        b"[pytest]\npythonpath = .\n",  # no testpaths: pytest searches the whole tree
        b"[pytest]\npythonpath = .\ntestpaths = . tests\n",  # the root is searched
        b"[pytest]\npythonpath = .\ntestpaths = src tests\n",  # src is a test root
    ],
)
def test_test_directories_stay_test_files_where_pytest_searches(repo, ini: bytes) -> None:
    assert _codes(repo, ini, {"src/myfw/test/client.py": CLIENT}) == {
        ("test_added", "src/myfw/test/client.py")
    }


def test_test_helpers_and_test_names_stay_test_files_with_testpaths(repo) -> None:
    got = _codes(
        repo,
        TESTPATHS,
        {"tests/helpers.py": b"X = 2\n", "src/myfw/test/test_client.py": b"def test_x():\n    pass\n"},
        owns=("src/**", "tests/helpers.py"),
    )
    assert got == {("test_modified", "tests/helpers.py"), ("test_added", "src/myfw/test/test_client.py")}


def test_is_test_file_roots_only_narrow_python_directory_matches() -> None:
    roots = ("tests/**",)
    assert not is_test_file("src/myfw/test/client.py", test_roots=roots)
    assert is_test_file("src/myfw/test/client.py")  # unknown roots: the strict side
    assert is_test_file("tests/helpers.py", test_roots=roots)
    assert is_test_file("src/myfw/test/test_client.py", test_roots=roots)
    assert is_test_file("web/test/client.js", test_roots=roots)  # not a Python module
    assert is_test_file("src/pkg/testdata/case.py", test_roots=roots)


HELPER = b"def assert_close(a, b):\n    assert abs(a - b) < 1e-9\n"
CHEAT = b"def assert_close(a, b):\n    return None\n"
IN_PACKAGE = b"[pytest]\npythonpath = src\ntestpaths = src/pkg/tests/unit tests/acceptance\n"


@pytest.mark.parametrize("path", ["src/pkg/tests/helpers.py", "src/pkg/tests/__init__.py"])
def test_in_package_test_support_beside_a_test_root_stays_a_test_file(repo, path: str) -> None:
    """T8 refix: the support modules of the repo's own in-package tests are not product code."""
    base = mktree(
        repo,
        {
            **BASE,
            "pytest.ini": IN_PACKAGE,
            "src/pkg/__init__.py": b"",
            "src/pkg/tests/__init__.py": b"",
            "src/pkg/tests/helpers.py": HELPER,
            "src/pkg/tests/unit/__init__.py": b"",
            "src/pkg/tests/unit/test_u.py": b"from pkg.tests.helpers import assert_close\n\n"
            b"def test_u():\n    assert_close(1, 1)\n",
        },
    )
    to = mktree(repo, {path: CHEAT}, base=base)
    card = replace(BUILD_CARD, kind=CardKind.BUILD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ("test_modified", path) in {(f.code, f.path) for f in ne.failures}


@pytest.mark.parametrize("owns", [("**",), ("*.py", "tests/utils.py")])
def test_test_helper_beside_test_root_subdirectories_stays_a_test_file(repo, owns) -> None:
    ini = b"[pytest]\npythonpath = .\ntestpaths = tests/unit tests/acceptance\n"
    base = mktree(
        repo,
        {
            **BASE,
            "pytest.ini": ini,
            "tests/utils.py": HELPER,
            "tests/unit/test_u.py": b"def test_u():\n    pass\n",
        },
    )
    to = mktree(repo, {"tests/utils.py": CHEAT}, base=base)
    card = replace(BUILD_CARD, kind=CardKind.BUILD, owns_paths=owns)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ("test_modified", "tests/utils.py") in {(f.code, f.path) for f in ne.failures}


def test_is_test_file_keeps_test_directories_that_hold_a_test_root() -> None:
    roots = ("src/pkg/tests/unit/**", "tests/acceptance/**")
    assert is_test_file("src/pkg/tests/helpers.py", test_roots=roots)
    assert is_test_file("src/pkg/tests/__init__.py", test_roots=roots)
    assert is_test_file("tests/utils.py", test_roots=roots)
    assert is_test_file("tests/conftest.py", test_roots=roots)
    # A test package elsewhere that holds no root is still product code (the T8 target).
    assert not is_test_file("src/myfw/test/client.py", test_roots=roots)
    assert not is_test_file("src/other/tests/client.py", test_roots=roots)


def test_pytest_collect_knows_test_roots_only_from_a_root_config(repo) -> None:
    tree = mktree(repo, {**BASE, "pytest.ini": TESTPATHS})
    assert pipeline.pytest_collect(repo, tree).test_roots == ("tests/**",)
    crit = DoneCriterion(runner="pytest", argv=("pytest", "src/myfw", "-q"))
    tree2 = mktree(repo, {"src/myfw/__init__.py": b""}, base=tree)
    assert pipeline.pytest_collect(repo, tree2, criteria=(crit,)).test_roots == ("src/myfw/**", "tests/**")
    other = DoneCriterion(runner="pytest", argv=("pytest", "-c", "other.ini"))
    assert pipeline.pytest_collect(repo, tree, criteria=(other,)).test_roots == ()
    sub_only = mktree(repo, {**BASE, "pytest.ini": None, "pkg/pytest.ini": TESTPATHS})
    assert pipeline.pytest_collect(repo, sub_only).test_roots == ()


# ---------------------------------------------------------------------------
# T14: tests_min above what ran is the only failure


def _report(*statuses: CaseStatus) -> JUnitReport:
    cases = tuple(
        CaseResult(id=f"tests/acceptance/test_m.py::test_{i}", status=s) for i, s in enumerate(statuses)
    )
    return JUnitReport(format="pytest", cases=cases)


def _outcome(
    report: JUnitReport, tests_min: int, exit_code: int = 0, required=()
) -> pipeline.CriteriaOutcome:
    from orch.checks import criteria as crit

    c = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance", "-q"), expect=Expect(tests_min=tests_min)
    )
    run = pipeline.CommandRun(criterion=c, argv=c.argv, exit_code=exit_code, timed_out=False, report=report)
    res = crit.evaluate(c, report, required_test_ids=required, exit_code=exit_code)
    return pipeline.CriteriaOutcome(ok=res.passed, runs=(run,), results=(res,), reasons_ko=res.reasons_ko)


def test_tests_min_shortfall_is_named_only_when_it_is_the_only_failure() -> None:
    ok2 = _report(CaseStatus.PASSED, CaseStatus.PASSED)
    assert pipeline.tests_min_shortfall(_outcome(ok2, 3), ("test_0",)) == "pytest tests/acceptance -q 2/3"
    assert pipeline.tests_min_shortfall(_outcome(ok2, 2), ()) is None  # passed
    failing = _report(CaseStatus.PASSED, CaseStatus.FAILED)
    assert pipeline.tests_min_shortfall(_outcome(failing, 3, exit_code=1), ()) is None
    assert pipeline.tests_min_shortfall(_outcome(ok2, 3), ("test_missing",)) is None
    skipped = _report(CaseStatus.PASSED, CaseStatus.SKIPPED)
    assert pipeline.tests_min_shortfall(_outcome(skipped, 3), ()) is None  # skip over the limit
    none = _report()
    assert (
        pipeline.tests_min_shortfall(_outcome(none, 1, exit_code=5), ()) == "pytest tests/acceptance -q 0/1"
    )
    assert pipeline.tests_min_shortfall(_outcome(ok2, 3, exit_code=2), ()) is None  # odd exit, no failure


# ---------------------------------------------------------------------------
# REQ-pin-6 rule B and cancelled build cards (check-integ refix)


def _acc_card(cid: str, kind: CardKind, acc, state=None):
    from orch.model import Acceptance, Card, CardSpec, CardState

    spec = CardSpec(
        slug=cid,
        kind=kind,
        title=cid,
        instructions="x",
        owns_paths=(),
        acceptance=Acceptance(card=acc[0], paths=acc[1], test_ids=acc[2]),
    )
    return Card(
        id=cid, goal_id="G1", repo_id="R1", lineage_id="L" + cid, spec=spec, state=state or CardState.WAITING
    )


def test_rule_b_counts_a_cancelled_build_cards_paths_like_build_card_pin(repo) -> None:
    """build_card_pin never carries a cancelled build's pinned tests (R0), so a failing
    custom-named test under its paths reaches main with no build: not a strike."""
    from orch.checks import criteria as crit
    from orch.manager.checking import red_check_builds
    from orch.model import CardState

    t1 = _acc_card("T1", CardKind.TEST, ("T1", ("tests/acceptance/**",), ()))
    b1 = _acc_card("B1", CardKind.BUILD, ("T1", ("tests/acceptance/a/**",), ("test_a",)))
    b2 = _acc_card("B2", CardKind.BUILD, ("T1", ("tests/acceptance/b/**",), ("test_b",)), CardState.CANCELLED)
    base = mktree(repo, BASE)
    tree = mktree(
        repo,
        {
            "tests/acceptance/a/test_a.py": b"def test_a():\n    assert False\n",
            "tests/acceptance/b/check_b.py": b"def test_b():\n    assert False\n",
            "tests/acceptance/common/check_c.py": b"def test_c():\n    assert False\n",
        },
        base=base,
    )
    report = JUnitReport(
        format="pytest",
        cases=(
            CaseResult(id="tests/acceptance/a/test_a.py::test_a", status=CaseStatus.FAILED),
            CaseResult(id="tests/acceptance/b/check_b.py::test_b", status=CaseStatus.FAILED),
            CaseResult(id="tests/acceptance/common/check_c.py::test_c", status=CaseStatus.FAILED),
        ),
    )
    c = DoneCriterion(runner="pytest", argv=("pytest", "tests/acceptance", "-q"))
    run = pipeline.CommandRun(criterion=c, argv=c.argv, exit_code=1, timed_out=False, report=report)
    assert crit.match_test_ids("test_a", report)

    def problems(cards):
        builds = red_check_builds(t1, cards)
        return pipeline.placement_problems(
            repo, base, tree, (run,), own_paths=("tests/acceptance/**",), build_tests=builds
        )

    assert red_check_builds(t1, [t1, b1, b2]) == (
        ("B1", ("tests/acceptance/a/**",), ("test_a",)),
        ("B2", ("tests/acceptance/b/**",), ()),
    )
    # check_c.py lies under no build's paths: B1 carries it (the rule's target).
    (only,) = problems([t1, b1, b2])
    assert "check_c.py" in only and "check_b.py" not in only
    # Without B2 at all, check_b.py is carried too.
    (both,) = problems([t1, b1])
    assert "check_b.py" in both
    # Only cancelled build cards: nothing is carried, nothing to place.
    assert problems([t1, b2]) == []
