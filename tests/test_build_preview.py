"""DN-18: the build preview at the test card's red check.

Each build card's ``done_criteria`` run in R2 on the start tree the test card's pin
would give it, before the pin: a test placed where the build does not carry it fails
the test card's red check (the test worker fixes it); the build card's own problems
hold it as the test card is pinned, before any paid build. Pure rules
(``pipeline.preview_findings``), the JUnit and pin helpers, one real pytest run on
``LocalR2Backend``, the manager wiring on the fake world, and a real-Docker variant
behind ORCH_DOCKER_TESTS.
"""

from __future__ import annotations

import os
import subprocess
from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest

from orch import acceptance, pipeline
from orch.checks.junit import PYTEST, CaseResult, CaseStatus, JUnitReport, import_error, parse_junit
from orch.model import CardState, CheckOutcome, CheckPurpose, DoneCriterion, Expect, HoldKind
from orch.pipeline import CommandRun, R2Plan
from orch.runners import docker as dk
from orch.runners.base import R2Result
from orch.store import repo as store
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CRIT,
    RED_TEST,
    commit,
    make_canonical,
    mktree,
)
from r2_local import LocalR2Backend
from test_manager_fakes import CALC_WITH_MUL, World, crit, e2e
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

# ---------------------------------------------------------------------------
# JUnit: the module an import error names


def test_import_error_reads_the_module_and_the_missing_name() -> None:
    assert import_error("ModuleNotFoundError: No module named 'calc.mul'") == ("calc.mul", "")
    assert import_error("ImportError: cannot import name 'mul' from 'calc' (/w/calc.py)") == ("calc", "mul")
    assert import_error("could not import 'numpy': No module named 'numpy'") == ("numpy", "")
    assert import_error("AssertionError: assert 1 == 2") is None
    assert import_error(None) is None
    # The last one: a traceback quotes earlier lines.
    text = "E   from x import y\nNo module named 'a'\n...\nNo module named 'b'"
    assert import_error(text) == ("b", "")


def test_a_collection_error_keeps_the_module_its_import_error_names() -> None:
    xml = (
        b'<testsuites><testsuite name="pytest" tests="2" failures="0" errors="1" skipped="0">'
        b'<testcase classname="" name="tests.acceptance.a.test_mul">'
        b'<error message="collection failure">tests/acceptance/a/test_mul.py:1: in &lt;module&gt;\n'
        b"    from helpers import cases\n"
        b"E   ModuleNotFoundError: No module named 'helpers'</error></testcase>"
        b'<testcase classname="tests.test_calc" name="test_add" file="tests/test_calc.py"/>'
        b"</testsuite></testsuites>"
    )
    rep = parse_junit(xml, runner="pytest")
    assert rep.collection_errors == ("tests/acceptance/a/test_mul.py",)
    assert rep.collection_missing == (("tests/acceptance/a/test_mul.py", "helpers", ""),)


# ---------------------------------------------------------------------------
# acceptance: the pin without its ref, and what a card may make


def test_preview_pin_is_the_later_pin_without_its_ref(tmp_path: Path) -> None:
    repo = make_canonical(tmp_path)
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    kw: dict[str, Any] = dict(
        card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    pre = acceptance.preview_pin(repo, **kw)
    assert repo.ref_value(acceptance.pin_ref("C00001")) is None
    real = acceptance.pin(repo, **kw)
    assert (pre.commit, pre.tree, pre.paths, dict(pre.file_hashes)) == (
        real.commit,
        real.tree,
        real.paths,
        dict(real.file_hashes),
    )
    with pytest.raises(acceptance.PinError):
        acceptance.preview_pin(repo, **{**kw, "test_result_tree": base_tree})


def test_module_makeable_follows_the_owns_globs() -> None:
    assert acceptance.module_makeable("calc", ["calc.py"])
    assert acceptance.module_makeable("calc", ["src/calc/**"])
    assert acceptance.module_makeable("pkg.extra", ["pkg/extra.py"])
    assert not acceptance.module_makeable("subm", ["calc.py"])
    assert not acceptance.module_makeable("numpy", ["calc.py"])
    assert not acceptance.module_makeable("not-a-name", ["**"])


# ---------------------------------------------------------------------------
# preview_findings: the pure rules

A = "tests/acceptance/a"
B = "tests/acceptance/b"
TEST_PATHS = (f"{A}/**", f"{B}/**")  # AP(T)
BASE_FILES = ("pytest.ini", "calc.py", "tests/test_calc.py")


def case(cid: str, status: str = "failed", message: str = "assert False", **kw: Any) -> CaseResult:
    return CaseResult(id=cid, status=CaseStatus(status), message=message, **kw)


def run(
    *cases: CaseResult,
    tests_min: int = 1,
    errors: tuple[str, ...] = (),
    missing: tuple[tuple[str, str, str], ...] = (),
    report: bool = True,
    argv: tuple[str, ...] = ("pytest", A, "-q"),
) -> CommandRun:
    crit_ = DoneCriterion(runner="pytest", argv=argv, expect=Expect(tests_min=tests_min))
    rep = (
        JUnitReport(
            format=PYTEST,
            cases=tuple(sorted(cases, key=lambda c: c.id)),
            collection_errors=errors,
            collection_missing=missing,
        )
        if report
        else None
    )
    return CommandRun(criterion=crit_, argv=argv, exit_code=1, timed_out=False, report=rep)


def findings(runs: list[CommandRun], **kw: Any) -> pipeline.PreviewOutcome:
    written = kw.pop("written", (f"{A}/test_mul.py", f"{B}/test_sub.py"))
    args: dict[str, Any] = dict(
        build_id="C00002",
        listed=("test_mul",),
        own_paths=(f"{A}/**",),
        carried_paths=(f"{A}/**",),
        start_files=(*BASE_FILES, f"{A}/test_mul.py"),
        pin_files=(*BASE_FILES, *written),
        written=written,
        provided=("calc.py",),
        red_runs=[run(case(f"{A}/test_mul.py::test_mul"), case(f"{B}/test_sub.py::test_sub"))],
        test_paths=TEST_PATHS,
    )
    args.update(kw)
    return pipeline.preview_findings(runs, **args)


MUL_RED = "ImportError: cannot import name 'mul' from 'calc' (/w/calc.py)"


def test_an_import_the_build_makes_is_expected_red() -> None:
    out = findings([run(case(f"{A}/test_mul.py::test_mul", message=MUL_RED))])
    assert out.ok and out.expected_red == ("calc",)
    assert not out.placement_ko and not out.card_problems_ko


@pytest.mark.parametrize("module", ["tests.acceptance.b", "tests.acceptance.b.cases"])
def test_a_helper_only_another_builds_start_tree_has_is_misplaced(module: str) -> None:
    """The test imports a helper the test card wrote under another build card's path."""
    msg = f"ModuleNotFoundError: No module named '{module}'"
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=msg))],
        written=(f"{A}/test_mul.py", f"{B}/cases.py", f"{B}/test_sub.py"),
    )
    assert not out.ok and not out.card_problems_ko
    assert module in out.placement_ko[0] and "C00002" in out.placement_ko[0]


def test_a_module_present_but_not_loading_is_the_test_workers() -> None:
    msg = "ModuleNotFoundError: No module named 'helpers'"
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=msg))],
        start_files=(*BASE_FILES, f"{A}/test_mul.py", "tests/helpers.py"),
    )
    assert out.placement_ko and "helpers" in out.placement_ko[0]
    assert not out.card_problems_ko


def test_a_listed_test_importing_what_nothing_can_make_holds_the_build() -> None:
    msg = "ModuleNotFoundError: No module named 'numpy'"
    out = findings([run(case(f"{A}/test_mul.py::test_mul", message=msg))])
    assert not out.placement_ko
    assert out.card_problem_ko is not None and out.card_problem_ko.startswith(pipeline.PREVIEW_UNMAKEABLE_KO)
    assert "numpy" in out.card_problem_ko


def test_an_unlisted_written_test_importing_what_the_build_cannot_make_is_placement() -> None:
    out = findings(
        [
            run(
                case(f"{A}/test_mul.py::test_mul", message=MUL_RED),
                case(f"{A}/test_cross.py::test_cross", message="ModuleNotFoundError: No module named 'subm'"),
            )
        ],
        written=(f"{A}/test_mul.py", f"{A}/test_cross.py", f"{B}/test_sub.py"),
        start_files=(*BASE_FILES, f"{A}/test_mul.py", f"{A}/test_cross.py"),
    )
    assert out.placement_ko and "test_cross" in out.placement_ko[0]
    assert not out.card_problems_ko


def test_too_few_collected_tests_hold_the_build() -> None:
    out = findings([run(case(f"{A}/test_mul.py::test_mul", message=MUL_RED), tests_min=3)])
    assert not out.placement_ko
    assert out.card_problem_ko is not None and out.card_problem_ko.startswith(pipeline.CRITERION_TESTS_MIN_KO)
    assert f"pytest {A} -q 1/3" in out.card_problem_ko


def test_a_listed_test_the_criteria_skip_although_carried_holds_the_build() -> None:
    other = run(case("tests/test_calc.py::test_add", "passed"), argv=("pytest", "tests/test_calc.py"))
    out = findings([other])
    assert out.card_problem_ko is not None and out.card_problem_ko.startswith(
        pipeline.PREVIEW_UNRUN_LISTED_KO
    )
    assert not out.placement_ko


def test_a_listed_test_in_a_file_the_build_does_not_carry_is_placement() -> None:
    red = [run(case(f"{B}/test_mul.py::test_mul"))]
    out = findings(
        [run(case("tests/test_calc.py::test_add", "passed"))],
        written=(f"{B}/test_mul.py",),
        start_files=BASE_FILES,
        red_runs=red,
    )
    assert out.placement_ko and "test_mul" in out.placement_ko[0]
    assert not out.card_problems_ko


@pytest.mark.parametrize(
    "status,kw",
    [("passed", {}), ("skipped", {"message": "skip"}), ("error", {"message": "fixture 'db' not found"})],
)
def test_a_listed_test_that_is_not_red_on_the_build_start_tree_is_placement(
    status: str, kw: dict[str, Any]
) -> None:
    out = findings([run(case(f"{A}/test_mul.py::test_mul", status, **kw))])
    assert out.placement_ko and f"{A}/test_mul.py::test_mul" in out.placement_ko[-1]


def test_a_failing_carried_file_the_criteria_never_run_is_placement() -> None:
    """U0 at the red check: test_cross.py rides with this build to main, red."""
    red = [run(case(f"{A}/test_mul.py::test_mul"), case(f"{A}/test_cross.py::test_cross"))]
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=MUL_RED), argv=("pytest", f"{A}/test_mul.py"))],
        written=(f"{A}/test_mul.py", f"{A}/test_cross.py"),
        start_files=(*BASE_FILES, f"{A}/test_mul.py", f"{A}/test_cross.py"),
        red_runs=red,
    )
    assert out.placement_ko and f"{A}/test_cross.py" in out.placement_ko[0]
    assert not out.card_problems_ko


def test_a_collection_error_on_an_expected_module_leaves_counts_to_the_backstop() -> None:
    out = findings(
        [run(tests_min=5, errors=(f"{A}/test_mul.py",), missing=((f"{A}/test_mul.py", "calc", "mul"),))]
    )
    assert out.ok and out.unknown_ko == pipeline.PREVIEW_STOPPED_KO


def test_collection_errors_split_between_the_test_worker_and_the_card() -> None:
    written = findings([run(errors=(f"{A}/test_mul.py",))])
    assert written.placement_ko and f"{A}/test_mul.py" in written.placement_ko[0]
    main = findings([run(errors=("tests/test_calc.py",))])
    assert main.card_problem_ko is not None and main.card_problem_ko.startswith(
        pipeline.PREVIEW_MAIN_COLLECT_KO
    )


def test_a_run_without_junit_concludes_nothing_about_it() -> None:
    out = findings([run(report=False, tests_min=9)])
    assert out.ok and out.unknown_ko == pipeline.PREVIEW_NO_JUNIT_KO


# ---------------------------------------------------------------------------
# build_preview: one real pytest run (LocalR2Backend)


def _plan(backend: Any) -> R2Plan:
    return R2Plan(backend=backend, image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120)


def _preview(tmp_path: Path, backend: Any, build: Any) -> pipeline.PreviewOutcome:
    repo = make_canonical(tmp_path)
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    full = acceptance.preview_pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[full])
    tmp = tmp_path / "r2tmp"
    tmp.mkdir()
    return pipeline.build_preview(
        _plan(backend),
        repo,
        card=build,
        build_id="C00002",
        base_tree=base_tree,
        start_tree=start,
        pin=full,
        full_pin=full,
        red_runs=(),
        provided=("calc.py",),
        job_id="A1-pv0",
        tmp_dir=tmp,
    )


def test_build_preview_runs_the_build_criteria_on_its_start_tree(tmp_path: Path) -> None:
    backend = LocalR2Backend()
    out = _preview(tmp_path, backend, BUILD_CARD)
    assert out.ok, (out.placement_ko, out.card_problems_ko)
    assert out.expected_red == ("calc",)
    assert [j.job_id for j in backend.jobs] == ["A1-pv0"]
    assert "tests/acceptance/test_mul.py" in backend.jobs[0].names


def test_build_preview_holds_a_tests_min_no_build_can_reach(tmp_path: Path) -> None:
    card = replace(BUILD_CARD, done_criteria=(replace(CRIT, expect=Expect(tests_min=3)),))
    out = _preview(tmp_path, LocalR2Backend(), card)
    assert not out.placement_ko
    assert out.card_problem_ko is not None and "2/3" in out.card_problem_ko


def test_build_preview_leaves_an_unreachable_criterion_to_the_start_check(tmp_path: Path) -> None:
    card = replace(
        BUILD_CARD, done_criteria=(replace(CRIT, argv=("pytest", "tests/acceptance/test_gone.py", "-q")),)
    )
    backend = LocalR2Backend()
    out = _preview(tmp_path, backend, card)
    assert out.ok and out.unknown_ko == pipeline.PREVIEW_UNREACHABLE_KO
    assert backend.jobs == []


# ---------------------------------------------------------------------------
# The manager: stored results, the hold at the pin, reuse after an R2 problem

MUL = "def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
SUB = "def test_sub():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"
E2E = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 2) == 4\n"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _two_builds() -> list[dict[str, Any]]:
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "수락 테스트",
            "instructions": "mul/sub 테스트",
            "owns_paths": [f"{A}/**", f"{B}/**"],
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul",
            "instructions": "calc.py에 mul",
            "owns_paths": ["calc.py"],
            "acceptance": {"card": "T1", "paths": [f"{A}/**"], "test_ids": ["test_mul"]},
            "done_criteria": [crit("pytest", A, "-q", tests_min=1)],
        },
        {
            "slug": "B2",
            "kind": "build",
            "title": "sub",
            "instructions": "subm.py에 sub",
            "owns_paths": ["subm.py"],
            "acceptance": {"card": "T1", "paths": [f"{B}/**"], "test_ids": ["test_sub"]},
            "done_criteria": [crit("pytest", B, "-q", tests_min=1)],
        },
        e2e(E2E),
    ]


def test_an_r2_problem_in_a_preview_checks_again_and_reuses_the_stored_one(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    files = {f"{A}/test_mul.py": MUL, f"{B}/test_sub.py": SUB}
    world.behave(
        {
            "C00001": [{"do": "done", "files": files}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "blocked"}] * 3,
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    failed: list[str] = []
    real_run = world.r2.run

    def flaky(job: Any) -> R2Result:
        if job.job_id.endswith("-pv1") and not failed:
            failed.append(job.job_id)
            return R2Result(job_id=job.job_id, results=(), infra_error="R2 컨테이너를 만들지 못했습니다")
        return real_run(job)

    world.r2.run = flaky  # type: ignore[method-assign]
    t1, b1, b2, _e = world.add_cards(m, gid, _two_builds())
    world.drive(m, lambda: world.state(m, t1) in (CardState.PINNED, CardState.HELD), timeout=300)
    assert world.state(m, t1) is CardState.PINNED, world.describe(m)
    assert failed, "the injected R2 problem never happened"
    ids = [j.job_id for j in world.r2.jobs]
    assert len([i for i in ids if i.endswith("-pv0")]) == 1  # reused on the second check
    assert len([i for i in ids if i.endswith("-pv1")]) == 1  # the real one, after the R2 problem
    (aid,) = [a.id for a in world.attempts(m, t1)]
    for bid in (b1, b2):
        rec = store.latest_check_result(m.conn, "R1", CheckPurpose.BUILD_PREVIEW, card_id=bid, attempt_id=aid)
        assert rec is not None and rec.outcome is CheckOutcome.PASS, rec
        assert rec.report["expected_red"]
        assert world.state(m, bid) is not CardState.HELD
    assert store.get_lineage(m.conn, world.card(m, t1).lineage_id).strikes == 0


def test_a_build_card_problem_found_by_the_preview_is_held_at_the_pin(world: World) -> None:
    """A listed test importing a module no card makes (and the image lacks): the test card
    is pinned (its work is fine), the build card held before any paid run."""
    cards = _two_builds()
    numpy_test = "def test_mul():\n    import numpy_not_here\n\n    assert numpy_not_here.mul(2, 3) == 6\n"
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": {f"{A}/test_mul.py": numpy_test, f"{B}/test_sub.py": SUB}}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "blocked"}] * 3,
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    t1, b1, b2, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, b1) is CardState.HELD, timeout=300)
    assert world.state(m, t1) is CardState.PINNED
    held = world.card(m, b1)
    assert (held.hold_reason or "").startswith(pipeline.PREVIEW_UNMAKEABLE_KO)
    assert "numpy_not_here" in held.hold_reason
    assert world.attempts(m, b1) == []
    hold = store.card_hold(m.conn, b1)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert hold.facts["check"] == "build_preview" and hold.facts["test_card"] == t1
    assert world.state(m, b2) is not CardState.HELD


# ---------------------------------------------------------------------------
# Review round (DN-18): no false hold, no strike the test worker cannot fix


@pytest.mark.parametrize(
    "flags", [("-x",), ("--exitfirst",), ("--maxfail=1",), ("--maxfail", "2"), ("-qx",), ("-vx",)]
)
def test_a_run_that_stops_at_its_first_failure_leaves_the_counts_to_the_backstop(
    flags: tuple[str, ...],
) -> None:
    """correctness-1: before the build every listed test is red, so a criterion with -x or
    --maxfail stops at the first one; the tests it never ran are no build-card problem."""
    red = [run(case(f"{A}/test_mul.py::test_mul"), case(f"{A}/test_mul.py::test_div"))]
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=MUL_RED), tests_min=2, argv=("pytest", *flags, A))],
        listed=("test_mul", "test_div"),
        red_runs=red,
    )
    assert out.ok and not out.card_problems_ko, out.card_problems_ko
    assert out.unknown_ko is not None and pipeline.PREVIEW_EARLY_STOP_KO in out.unknown_ko


@pytest.mark.parametrize(
    "kind,argv,stops",
    [
        (PYTEST, ("pytest", "-x", "tests"), True),
        (PYTEST, ("pytest", "--maxfail", "3", "tests"), True),
        (PYTEST, ("pytest", "--maxfail=0", "tests"), False),
        (PYTEST, ("pytest", "-x", "--maxfail=0", "tests"), False),
        (PYTEST, ("pytest", "-k", "x", "tests"), False),
        (PYTEST, ("pytest", "-kx", "tests"), False),
        (PYTEST, ("pytest", "-rx", "tests"), False),
        (PYTEST, ("pytest", "-q", "tests"), False),
        (PYTEST, ("pytest", "tests", "--", "-x"), False),
        ("jest", ("npx", "jest", "--bail"), True),
        ("jest", ("npx", "jest", "-b"), True),
        ("jest", ("npx", "jest", "--bail=0"), False),
        ("vitest", ("npx", "vitest", "run", "--bail=1"), True),
        ("vitest", ("npx", "vitest", "run", "--bail", "2"), True),
        ("vitest", ("npx", "vitest", "run"), False),
        ("gotestsum", ("go", "test", "-failfast", "./..."), True),
        ("gotestsum", ("gotestsum", "--", "--failfast", "./..."), True),
        ("gotestsum", ("go", "test", "-failfast=false", "./..."), False),
        ("gotestsum", ("go", "test", "-x", "./..."), False),
        ("nextest", ("cargo", "nextest", "run"), True),
        ("nextest", ("cargo", "nextest", "run", "--no-fail-fast"), False),
        ("nextest", ("cargo", "nextest", "run", "--max-fail=all"), False),
    ],
)
def test_stops_early_reads_each_runners_options(kind: str, argv: tuple[str, ...], stops: bool) -> None:
    assert pipeline.stops_early(kind, argv) is stops


def test_a_short_listed_id_also_naming_a_passing_main_test_is_no_placement() -> None:
    """correctness-2: the short id test_add suffix-matches main's passing test too; only the
    test card's own matches have to be red before the build."""
    ext = f"{A}/test_ext.py"
    red_ext = "ImportError: cannot import name 'ext' from 'calc' (/w/calc.py)"
    out = findings(
        [
            run(
                case("tests/test_calc.py::test_add", "passed"),
                case(f"{ext}::test_add", message=red_ext),
                argv=("pytest", "tests", "-q"),
            )
        ],
        listed=("test_add",),
        written=(ext,),
        start_files=(*BASE_FILES, ext),
        red_runs=[run(case(f"{ext}::test_add"))],
    )
    assert out.ok, (out.placement_ko, out.card_problems_ko)


@pytest.mark.parametrize(
    "msg,extra",
    [
        ("ModuleNotFoundError: No module named 'tests.acceptance.a.cases'", ()),
        ("ModuleNotFoundError: No module named 'a.cases'", ()),
        (
            "ImportError: cannot import name 'CASES' from 'tests.acceptance.a.cases' (/w/x.py)",
            (f"{A}/cases.py",),
        ),
    ],
)
@pytest.mark.parametrize("provided", [("calc.py",), ("calc.py", *TEST_PATHS)])
def test_a_helper_missing_under_the_test_cards_own_paths_is_placement(
    msg: str, extra: tuple[str, ...], provided: tuple[str, ...]
) -> None:
    """correctness-3: only the test card may write under its own paths, so a helper missing
    there is its worker's to add, not a module no card can make. ``provided`` holds the
    test card's owns in the manager (a build waits for its test card): they make nothing."""
    files = (*BASE_FILES, f"{A}/test_mul.py", *extra)
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=msg))],
        start_files=files,
        pin_files=(*files, f"{B}/test_sub.py"),
        written=(f"{A}/test_mul.py", f"{B}/test_sub.py", *extra),
        provided=provided,
    )
    assert not out.card_problems_ko, out.card_problems_ko
    assert out.placement_ko and "cases" in out.placement_ko[0] and "C00002" in out.placement_ko[0]


@pytest.mark.parametrize(
    "module,provided,extra",
    [
        ("newpkg", ("calc.py", "lib/newpkg/**"), ("lib/oldpkg/__init__.py",)),  # pythonpath = lib
        ("calc2", ("calc.py", "lib/calc2.py"), ()),
        ("app.calc", ("calc.py",), ("backend/app/__init__.py", "backend/conftest.py")),
        ("newpkg", ("calc.py", "lib/newpkg/**", *TEST_PATHS), ()),
    ],
)
def test_a_new_top_level_module_outside_the_import_roots_is_left_to_the_backstop(
    module: str, provided: tuple[str, ...], extra: tuple[str, ...]
) -> None:
    """correctness-4, regression-1: like the start check, a top-level name no root has may
    come from another import root (pytest pythonpath, a conftest): neither a hold nor a strike."""
    msg = f"ModuleNotFoundError: No module named '{module}'"
    files = (*BASE_FILES, f"{A}/test_mul.py", f"{A}/test_new.py", *extra)
    out = findings(
        [
            run(
                case(f"{A}/test_mul.py::test_mul", message=msg),
                case(f"{A}/test_new.py::test_new", message=msg),
            )
        ],
        start_files=files,
        pin_files=(*files, f"{B}/test_sub.py"),
        written=(f"{A}/test_mul.py", f"{A}/test_new.py", f"{B}/test_sub.py"),
        provided=provided,
    )
    assert out.ok, (out.placement_ko, out.card_problems_ko)
    assert out.unknown_ko is not None and pipeline.PREVIEW_UNKNOWN_MODULE_KO in out.unknown_ko


def test_a_module_the_build_makes_under_the_test_files_own_root_is_expected() -> None:
    """regression-1 (rootdir layout): backend/conftest.py puts backend/ on sys.path, the
    test lives under backend/, and the build owns backend/app/calc.py: expected red."""
    test = "backend/tests/acceptance/b1/test_x.py"
    files = ("backend/conftest.py", "backend/app/__init__.py", "backend/app/core.py", test)
    out = findings(
        [run(case(f"{test}::test_x", message="ModuleNotFoundError: No module named 'app.calc'"))],
        listed=("test_x",),
        own_paths=("backend/tests/acceptance/b1/**",),
        carried_paths=("backend/tests/acceptance/b1/**",),
        start_files=files,
        pin_files=files,
        written=(test,),
        provided=("backend/app/calc.py", "backend/tests/acceptance/**"),
        red_runs=[run(case(f"{test}::test_x"))],
        test_paths=("backend/tests/acceptance/**",),
    )
    assert out.ok and out.expected_red == ("app.calc",), (out.placement_ko, out.card_problems_ko)


def test_a_helper_in_a_sibling_builds_path_is_misplaced_even_with_the_test_cards_owns() -> None:
    """The manager's ``provided`` holds the test card's owns: they must not make the
    sibling build's helper look like this build's to make."""
    msg = "ModuleNotFoundError: No module named 'tests.acceptance.b.cases'"
    out = findings(
        [run(case(f"{A}/test_mul.py::test_mul", message=msg))],
        written=(f"{A}/test_mul.py", f"{B}/cases.py", f"{B}/test_sub.py"),
        provided=("calc.py", *TEST_PATHS),
    )
    assert not out.ok and not out.card_problems_ko and not out.expected_red
    assert "tests.acceptance.b.cases" in out.placement_ko[0]


def test_tests_min_waits_for_a_dependency_the_base_does_not_have_yet() -> None:
    """regression-2: a chore card the build waits for may add the tests tests_min counts."""
    out = findings([run(case(f"{A}/test_mul.py::test_mul", message=MUL_RED), tests_min=5)], deps_pending=True)
    assert out.ok, out.card_problems_ko
    assert out.unknown_ko is not None and pipeline.PREVIEW_DEPS_PENDING_KO in out.unknown_ko


@pytest.mark.parametrize("flags,ini", [(("-x",), b""), ((), b"addopts = --maxfail=1\n")])
def test_build_preview_of_criteria_stopping_at_the_first_failure_holds_nothing(
    tmp_path: Path, flags: tuple[str, ...], ini: bytes
) -> None:
    """correctness-1 on a real pytest run: -x on the card, or --maxfail in the base config."""
    repo = make_canonical(tmp_path)
    base_tree = mktree(repo, {**BASE, "pytest.ini": BASE["pytest.ini"] + ini})
    base_c = commit(repo, base_tree)
    result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    full = acceptance.preview_pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[full])
    tmp = tmp_path / "r2tmp"
    tmp.mkdir()
    plan = _plan(LocalR2Backend())
    red = pipeline.run_job(plan, repo, tree=full.tree, criteria=(CRIT,), job_id="A1-red", tmp_dir=tmp)
    argv = ("pytest", *flags, "tests/acceptance", "-q")
    card = replace(BUILD_CARD, done_criteria=(replace(CRIT, argv=argv),))
    out = pipeline.build_preview(
        plan,
        repo,
        card=card,
        build_id="C00002",
        base_tree=base_tree,
        start_tree=start,
        pin=full,
        full_pin=full,
        red_runs=red.runs,
        provided=("calc.py",),
        job_id="A1-pv0",
        tmp_dir=tmp,
    )
    assert out.counts.get("failed") == 1  # the run really stopped at the first red test
    assert out.ok and not out.card_problems_ko, out.card_problems_ko


def test_a_dependency_not_merged_at_the_test_attempts_base_defers_tests_min(world: World) -> None:
    """regression-2 in the manager: B1 waits for chore CH1, which adds tests B1's tests_min
    counts. CH1 never merges here, so T1's preview cannot see them: B1 is not held at the pin."""
    cards = [
        {
            "slug": "T1",
            "kind": "test",
            "title": "수락 테스트",
            "instructions": "mul 테스트",
            "owns_paths": [f"{A}/**"],
            "done_criteria": [crit("pytest", A, "-q", tests_min=1)],
        },
        {
            "slug": "CH1",
            "kind": "chore",
            "title": "단위 테스트",
            "instructions": "tests/unit에 테스트를 더한다",
            "owns_paths": ["tests/unit/**"],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul",
            "instructions": "calc.py에 mul",
            "owns_paths": ["calc.py"],
            "depends_on": ["CH1"],
            "acceptance": {"card": "T1", "paths": [f"{A}/**"], "test_ids": ["test_mul"]},
            "done_criteria": [crit("pytest", "tests", "-q", tests_min=5)],
        },
        e2e(E2E),
    ]
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": {f"{A}/test_mul.py": MUL}}],
            "C00002": [{"do": "blocked"}] * 3,
            "C00003": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    t1, _ch, b1, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, t1) in (CardState.PINNED, CardState.HELD), timeout=300)
    assert world.state(m, t1) is CardState.PINNED, world.describe(m)
    (aid,) = [a.id for a in world.attempts(m, t1)]
    rec = store.latest_check_result(m.conn, "R1", CheckPurpose.BUILD_PREVIEW, card_id=b1, attempt_id=aid)
    assert rec is not None and rec.outcome is CheckOutcome.PASS, rec
    assert rec.report["unknown"] and pipeline.PREVIEW_DEPS_PENDING_KO in rec.report["unknown"]
    assert world.state(m, b1) is not CardState.HELD


EXTRA_NUMPY = "def test_extra():\n    import numpy_not_here\n\n    assert numpy_not_here\n"


def test_a_runner_only_one_build_lacks_does_not_skip_the_next_preview(world: World) -> None:
    """correctness-5, regression-4: pv0 hits a runner only B1's command needs (NO_RUNNER, not
    an R2 problem); pv1 still runs, so B2's placement problem fails T1's red check."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    files = {f"{A}/test_mul.py": MUL, f"{B}/test_sub.py": SUB, f"{B}/test_extra.py": EXTRA_NUMPY}
    world.behave(
        {
            "C00001": [{"do": "done", "files": files}] * 3,
            "C00002": [{"do": "blocked"}] * 3,
            "C00003": [{"do": "blocked"}] * 3,
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    real_run = world.r2.run

    def card_only_missing(job: Any) -> R2Result:
        if job.job_id.endswith("-pv0"):
            return R2Result(job_id=job.job_id, results=(), infra_error=f"{dk.EXE_MISSING_KO}: npx")
        return real_run(job)

    world.r2.run = card_only_missing  # type: ignore[method-assign]
    t1, b1, b2, _e = world.add_cards(m, gid, _two_builds())

    def strikes() -> int:
        return store.get_lineage(m.conn, world.card(m, t1).lineage_id).strikes

    world.drive(
        m, lambda: world.state(m, t1) in (CardState.PINNED, CardState.HELD) or strikes() > 0, timeout=300
    )
    aid = world.attempts(m, t1)[0].id
    assert any(j.job_id == f"{aid}-pv1" for j in world.r2.jobs), [j.job_id for j in world.r2.jobs]
    rec1 = store.latest_check_result(m.conn, "R1", CheckPurpose.BUILD_PREVIEW, card_id=b1, attempt_id=aid)
    assert rec1 is not None and rec1.outcome is CheckOutcome.NO_RUNNER
    rec2 = store.latest_check_result(m.conn, "R1", CheckPurpose.BUILD_PREVIEW, card_id=b2, attempt_id=aid)
    assert rec2 is not None and rec2.outcome is CheckOutcome.FAIL and rec2.report["placement"]
    assert strikes() == 1 and world.state(m, t1) is not CardState.PINNED


# ---------------------------------------------------------------------------
# Real Docker (not run by default)


@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1" or not os.environ.get("ORCH_R2_IMAGE"),
    reason="set ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE (an image with python3 and pytest)",
)
def test_build_preview_on_real_docker(tmp_path: Path) -> None:
    from orch.runners.docker import DockerLocalBackend

    image = os.environ["ORCH_R2_IMAGE"]
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode != 0:
        pytest.skip(f"docker image {image} not present")
    plan = replace(_plan(DockerLocalBackend()), image=image)
    repo = make_canonical(tmp_path)
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    full = acceptance.preview_pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[full])
    tmp = tmp_path / "r2tmp"
    tmp.mkdir()
    kw: dict[str, Any] = dict(
        build_id="C00002",
        base_tree=base_tree,
        start_tree=start,
        pin=full,
        full_pin=full,
        red_runs=(),
        provided=("calc.py",),
        tmp_dir=tmp,
    )
    ok = pipeline.build_preview(plan, repo, card=BUILD_CARD, job_id="D1-pv0", **kw)
    assert ok.ok and ok.expected_red == ("calc",), ok
    short = replace(BUILD_CARD, done_criteria=(replace(CRIT, expect=Expect(tests_min=3)),))
    held = pipeline.build_preview(plan, repo, card=short, job_id="D1-pv1", **kw)
    assert held.card_problem_ko is not None and "2/3" in held.card_problem_ko
