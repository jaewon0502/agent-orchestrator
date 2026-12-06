"""Tests for orch.checks.criteria: JUnit injection, pass rule, red check, baseline and flaky.

DESIGN §3.1, §3.2 item 6, §5, §8.1 items 3-4.
"""

from __future__ import annotations

import re

import pytest

from orch.checks.criteria import (
    CommandPlan,
    CriterionRefused,
    compare_with_baseline,
    evaluate,
    flaky_decision,
    inject_junit,
    match_test_ids,
    random_junit_path,
    red_check,
)
from orch.checks.junit import CaseResult, CaseStatus, JUnitReport
from orch.model import DoneCriterion, Expect

P = "/out/junit-0123.xml"


def crit(runner: str = "pytest", argv: tuple[str, ...] = ("pytest", "tests"), **expect) -> DoneCriterion:
    return DoneCriterion(runner=runner, argv=argv, expect=Expect(**expect))


def rep(
    cases: dict[str, str],
    *,
    collection_errors: tuple[str, ...] = (),
    deselected: int = 0,
    xfail: tuple[str, ...] = (),
    xpass: tuple[str, ...] = (),
) -> JUnitReport:
    return JUnitReport(
        format="pytest",
        cases=tuple(
            CaseResult(id=k, status=CaseStatus(v), xfail=k in xfail, xpass_strict=k in xpass)
            for k, v in sorted(cases.items())
        ),
        collection_errors=collection_errors,
        deselected=deselected,
    )


# ---------------------------------------------------------------------------
# random_junit_path, CommandPlan


def test_random_junit_path_is_unguessable():
    a, b = random_junit_path(), random_junit_path()
    assert a != b
    assert re.fullmatch(r"/out/junit-[0-9a-f]{32}\.xml", a)
    assert random_junit_path("/x/y").startswith("/x/y/junit-")
    with pytest.raises(ValueError):
        random_junit_path("out")


def test_command_plan_validation():
    with pytest.raises(ValueError):
        CommandPlan(argv=(), junit_path=P)
    with pytest.raises(ValueError):
        CommandPlan(argv=("a",), junit_path="rel.xml")
    with pytest.raises(ValueError):
        CommandPlan(argv=("a",), env={"BAD-KEY": "x"}, junit_path=P)
    with pytest.raises(ValueError):
        CommandPlan(argv=("a\0b",), junit_path=P)


# ---------------------------------------------------------------------------
# inject_junit


def test_inject_pytest():
    plan = inject_junit(crit(argv=("pytest", "tests/acceptance/search", "-q")), P)
    assert plan.argv == (
        "pytest",
        "tests/acceptance/search",
        "-q",
        f"--junitxml={P}",
        "-o",
        "junit_family=xunit1",
        "-p",
        "no:cacheprovider",
    )
    assert plan.env == {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"}
    assert plan.junit_path == P and plan.runner == "pytest"


def test_inject_pytest_goes_before_double_dash():
    plan = inject_junit(crit(argv=("python", "-m", "pytest", "-q", "--", "tests/x")), P)
    assert plan.argv[-2:] == ("--", "tests/x")
    assert f"--junitxml={P}" in plan.argv[:-2]


@pytest.mark.parametrize(
    "extra",
    [
        ("--junitxml=/work/out.xml",),
        ("--junit-xml", "/work/out.xml"),
        ("--junitprefix=x",),
        ("-o", "junit_family=xunit2"),
        ("-ojunit_suite_name=x",),
        ("--override-ini=junit_logging=all",),
        ("--override-ini", "junit_log_passing_tests=true"),
    ],
)
def test_inject_pytest_refuses_card_output_flags(extra):
    with pytest.raises(CriterionRefused, match="결과 파일 옵션"):
        inject_junit(crit(argv=("pytest", *extra, "tests")), P)


def test_inject_pytest_allows_unrelated_ini_override():
    plan = inject_junit(crit(argv=("pytest", "-o", "python_files=check_*.py", "tests")), P)
    assert plan.argv[:4] == ("pytest", "-o", "python_files=check_*.py", "tests")


def test_inject_vitest():
    plan = inject_junit(crit("vitest", ("npx", "vitest", "run")), P)
    assert plan.argv == (
        "npx",
        "vitest",
        "run",
        "--reporter=default",
        "--reporter=junit",
        f"--outputFile.junit={P}",
    )
    assert plan.env == {"CI": "true"}
    for bad in ("--outputFile=r.xml", "--outputFile.junit=r.xml"):
        with pytest.raises(CriterionRefused):
            inject_junit(crit("vitest", ("vitest", "run", bad)), P)


def test_inject_jest_uses_env():
    plan = inject_junit(crit("jest", ("npx", "jest", "src")), P)
    assert plan.argv == ("npx", "jest", "src", "--ci", "--reporters=default", "--reporters=jest-junit")
    assert plan.env["JEST_JUNIT_OUTPUT_FILE"] == P
    assert plan.env["JEST_JUNIT_CLASSNAME"] == "{filepath}"
    assert plan.env["JEST_JUNIT_TITLE"] == "{classname} {title}"
    assert plan.env["JEST_JUNIT_ANCESTOR_SEPARATOR"] == " > "
    assert plan.env["JEST_JUNIT_REPORT_TEST_SUITE_ERRORS"] == "true"
    with pytest.raises(CriterionRefused):
        inject_junit(crit("jest", ("jest", "--json", "--outputFile=r.json")), P)


def test_inject_gotestsum_after_executable():
    plan = inject_junit(crit("go", ("gotestsum", "--format", "dots", "--", "./...")), P)
    assert plan.argv == ("gotestsum", "--junitfile", P, "--format", "dots", "--", "./...")
    plan = inject_junit(crit("gotestsum", ("/usr/local/bin/gotestsum",)), P)
    assert plan.argv == ("/usr/local/bin/gotestsum", "--junitfile", P)
    for bad in ("--junitfile=x.xml", "--junitfile-testcase-classname=short"):
        with pytest.raises(CriterionRefused):
            inject_junit(crit("go", ("gotestsum", bad, "--", "./...")), P)


def test_go_test_is_refused():
    with pytest.raises(CriterionRefused, match="gotestsum"):
        inject_junit(crit("go", ("go", "test", "./...")), P)


def test_cargo_nextest_is_refused():
    with pytest.raises(CriterionRefused, match="nextest"):
        inject_junit(crit("cargo", ("cargo", "nextest", "run")), P)


@pytest.mark.parametrize(("runner", "argv"), [("mocha", ("mocha",)), ("pytest", ())])
def test_unknown_runner_or_empty_argv_is_refused(runner, argv):
    with pytest.raises(CriterionRefused):
        inject_junit(crit(runner, argv), P)


# ---------------------------------------------------------------------------
# match_test_ids


def test_match_test_ids():
    r = rep(
        {
            "tests/a.py::test_rank": "passed",
            "tests/a.py::test_p[1]": "passed",
            "tests/a.py::test_p[2]": "failed",
            "tests/a.py::TestX::test_m": "passed",
            "src/m.test.ts::math > adds": "passed",
        }
    )
    ids = lambda req: sorted(c.id for c in match_test_ids(req, r))  # noqa: E731
    assert ids("tests/a.py::test_rank") == ["tests/a.py::test_rank"]
    assert ids("test_rank") == ["tests/a.py::test_rank"]
    assert ids("rank") == []  # only whole :: segments
    assert ids("test_p") == ["tests/a.py::test_p[1]", "tests/a.py::test_p[2]"]
    assert ids("test_p[2]") == ["tests/a.py::test_p[2]"]
    assert ids("TestX::test_m") == ["tests/a.py::TestX::test_m"]
    assert ids("math > adds") == ["src/m.test.ts::math > adds"]
    assert ids("") == []


# ---------------------------------------------------------------------------
# evaluate (§3.1)

TWO_PASS = {"a.py::t1": "passed", "a.py::t2": "passed"}


@pytest.mark.parametrize(
    ("report", "expect", "required", "exit_code", "reason"),
    [
        (rep(TWO_PASS), {}, (), 0, None),
        (rep({"a.py::t1": "passed"}), {}, (), None, "최소 2개"),
        (rep(TWO_PASS | {"a.py::t3": "failed"}), {}, (), 1, "실패한 테스트가 1개"),
        (rep(TWO_PASS | {"a.py::t3": "error"}), {}, (), 1, "실패한 테스트가 1개"),
        (rep(TWO_PASS | {"a.py::t3": "failed"}), {"failed": 1}, (), 1, None),
        (rep(TWO_PASS | {"a.py::s": "skipped"}), {}, (), 0, "skip 1, xfail 0, deselect 0"),
        (rep(TWO_PASS | {"a.py::x": "skipped"}, xfail=("a.py::x",)), {}, (), 0, "skip 0, xfail 1"),
        (rep(TWO_PASS, deselected=1), {}, (), 0, "deselect 1"),
        (rep(TWO_PASS | {"a.py::s": "skipped"}, deselected=1), {"skipped": 2}, (), 0, None),
        # Skipped tests do not count toward tests_min.
        (rep({"a.py::t1": "passed", "a.py::s": "skipped"}), {"skipped": 1}, (), 0, "실행된 테스트가 1개"),
        (rep(TWO_PASS, collection_errors=("b.py",)), {}, (), 2, "불러오지 못한"),
        (rep(TWO_PASS), {}, ("t1", "t2"), 0, None),
        (rep(TWO_PASS), {}, ("t1", "t9"), 0, "수집되지 않았습니다: t9"),
        (
            rep(TWO_PASS | {"a.py::t3": "failed"}),
            {"failed": 1},
            ("t3",),
            1,
            "통과하지 못했습니다: a.py::t3 (실패)",
        ),
        (rep(TWO_PASS | {"a.py::s": "skipped"}), {"skipped": 1}, ("s",), 0, "a.py::s (건너뜀)"),
        (rep(TWO_PASS), {}, (), 3, "종료 코드 3"),
    ],
)
def test_evaluate(report, expect, required, exit_code, reason):
    res = evaluate(
        crit(**({"tests_min": 2} | expect)), report, required_test_ids=required, exit_code=exit_code
    )
    if reason is None:
        assert res.passed, res.reasons_ko
        assert res.reasons_ko == ()
    else:
        assert not res.passed
        assert any(reason in r for r in res.reasons_ko), res.reasons_ko
    assert res.counts["collected"] == report.collected


def test_evaluate_without_report():
    res = evaluate(crit(), None)
    assert not res.passed and res.reasons_ko == ("JUnit 결과가 없습니다",)


def test_evaluate_lists_at_most_five_ids():
    report = rep({f"a.py::t{i}": "failed" for i in range(8)})
    res = evaluate(crit(tests_min=1), report)
    assert any(r.endswith("외 3개") for r in res.reasons_ko), res.reasons_ko


# ---------------------------------------------------------------------------
# red_check (§3.2 item 6)

REQ = ("test_a", "test_b")
RED = {"t.py::test_a": "failed", "t.py::test_b": "failed"}


@pytest.mark.parametrize(
    ("report", "required", "reason"),
    [
        (rep(RED), REQ, None),
        (rep(RED | {"t.py::helper": "passed"}), REQ, None),
        (rep({"t.py::test_a": "failed", "t.py::test_b": "passed"}), REQ, "공허한 테스트"),
        (rep({"t.py::test_a": "failed", "t.py::other": "failed"}), REQ, "수집되지 않은 테스트: test_b"),
        (rep({"t.py::test_a": "failed"}), ("test_a",), "최소 2개"),
        (rep(RED, collection_errors=("u.py",)), REQ, "문법·임포트 오류"),
        (rep({"t.py::test_a": "failed", "t.py::test_b": "skipped"}), REQ, "건너뛰거나 xfail"),
        (rep(RED | {"t.py::test_b": "skipped"}, xfail=("t.py::test_b",)), REQ, "건너뛰거나 xfail"),
        (rep({"t.py::test_a": "failed", "t.py::test_b": "error"}), REQ, "준비 단계"),
        (rep(RED, xpass=("t.py::test_b",)), REQ, "strict xfail"),
        (rep(RED), (), "test_id가 없습니다"),
    ],
)
def test_red_check(report, required, reason):
    res = red_check(crit(tests_min=2), report, required)
    if reason is None:
        assert res.ok, res.reasons_ko
    else:
        assert not res.ok
        assert any(reason in r for r in res.reasons_ko), res.reasons_ko


def test_red_check_without_report():
    assert not red_check(crit(), None, ("x",)).ok


# ---------------------------------------------------------------------------
# compare_with_baseline (§8.1 item 4)


def test_baseline_same_is_fine():
    base = rep({"a::x": "passed", "a::y": "failed", "a::s": "skipped"})
    assert compare_with_baseline(base, base) == []


def test_baseline_ignores_tests_failing_on_base_and_new_failures():
    base = rep({"a::x": "passed", "a::y": "failed"})
    cand = rep({"a::x": "passed", "a::y": "failed", "a::new": "failed"})
    assert compare_with_baseline(base, cand) == []


def test_baseline_missing_and_broken():
    base = rep({"a::x": "passed", "a::y": "passed", "a::z": "passed"})
    cand = rep({"a::x": "passed", "a::y": "error"})
    reasons = compare_with_baseline(base, cand)
    assert any("사라졌습니다: a::z" in r for r in reasons), reasons
    assert any("통과하지 못합니다: a::y (오류)" in r for r in reasons), reasons


def test_baseline_skips_must_not_grow():
    base = rep({"a::x": "passed", "a::s": "skipped"})
    assert compare_with_baseline(base, rep({"a::x": "passed", "a::s": "skipped"})) == []
    cand = rep({"a::x": "passed", "a::s": "skipped", "a::t": "skipped"})
    assert any("1개에서 2개로" in r for r in compare_with_baseline(base, cand))
    cand = rep({"a::x": "passed", "a::s": "skipped"}, deselected=1)
    assert any("1개에서 2개로" in r for r in compare_with_baseline(base, cand))
    # Fewer skips is fine.
    assert compare_with_baseline(base, rep({"a::x": "passed", "a::s": "passed"})) == []


def test_baseline_collection_error():
    base = rep({"a::x": "passed"})
    cand = rep({"a::x": "passed"}, collection_errors=("b.py",))
    assert any("불러오지 못한" in r for r in compare_with_baseline(base, cand))


# ---------------------------------------------------------------------------
# flaky_decision (§5 v4)

PASS, FAIL = "passed", "failed"


@pytest.mark.parametrize(
    ("acceptance", "base", "cand", "expected"),
    [
        (False, [], [PASS, PASS, PASS], "pass"),
        (False, [PASS, FAIL, PASS], [FAIL, FAIL, FAIL], "task_fail"),
        (False, [PASS, FAIL, PASS], [FAIL, PASS, PASS], "flaky"),
        (False, [FAIL, FAIL, PASS], [FAIL, PASS, FAIL], "flaky"),
        (True, [PASS, FAIL, PASS], [FAIL, PASS, PASS], "task_fail"),  # acceptance: never flaky
        (False, [PASS, PASS, PASS], [FAIL, PASS, PASS], "task_fail"),  # 3/3 on base: regression
        (False, [FAIL, FAIL, FAIL], [FAIL, PASS, PASS], "task_fail"),
        (False, [PASS, FAIL], [FAIL, PASS, PASS], "task_fail"),  # fewer than 3 base runs
        (False, [], [FAIL, PASS, PASS], "task_fail"),  # new test
        (False, [PASS, "error", PASS], [CaseStatus.ERROR, CaseStatus.PASSED, None], "flaky"),
        (False, [PASS, "skipped", PASS], [None, PASS, PASS], "flaky"),
    ],
)
def test_flaky_decision(acceptance, base, cand, expected):
    assert flaky_decision("a::t", is_acceptance=acceptance, base_runs=base, cand_runs=cand) == expected


def test_flaky_decision_needs_candidate_runs():
    with pytest.raises(ValueError):
        flaky_decision("a::t", is_acceptance=False, base_runs=[], cand_runs=[])
