"""Review round 4, cluster placement: no failing acceptance test reaches main (§14).

U0/U1/U7: a pinned acceptance file a card brings to main that fails in the full test
after the card's own criteria passed is a card problem (held at once, names the file,
not a strike): the worker cannot change pinned files. U1: non-.py pytest cases (a
doctest ``test*.txt``) map to their file, so the red check can place them. U6: data
named like a JS spec is carried; a test-named Python helper that holds no test is
refused at the red check. U7: a test card that removes, renames or skips a passing
base test fails its red check instead of every build's full test.
Real git, real pytest through ``LocalR2Backend``.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import acceptance, pipeline
from orch.checks import runs_as_test
from orch.checks.junit import parse_junit
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState, DoneCriterion, Expect
from orch.pipeline import PINNED_TEST_RED_KO, R2Plan, Stage
from pipeline_fixtures import BASE, CALC_BROKEN_ADD, CALC_WITH_MUL, FULL, commit, make_canonical, mktree
from r2_local import LocalR2Backend

A, B, H = "tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/helpers/**"
MUL = b"def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
SUB = b"def test_sub():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"
CROSS = (
    b"def test_cross():\n    from calc import mul\n    from subm import sub\n\n"
    b"    assert sub(mul(2, 3), 1) == 5\n"
)
DOC = b"Round trip\n\n>>> from calc import mul\n>>> from subm import sub\n>>> sub(mul(2, 3), 1)\n5\n"
OLD = b"def test_add_old_name():\n    from calc import add\n\n    assert add(1, 1) == 2\n"
OLD_FILE = "tests/acceptance/a/test_calc_acc.py"


def crit(*args: str, tests_min: int = 1) -> DoneCriterion:
    return DoneCriterion(runner="pytest", argv=("pytest", *args, "-q"), expect=Expect(tests_min=tests_min))


def build(slug: str, paths: tuple[str, ...], ids: tuple[str, ...], *args: str) -> CardSpec:
    return CardSpec(
        slug=slug,
        kind=CardKind.BUILD,
        title=slug,
        instructions="x",
        owns_paths=("calc.py",),
        acceptance=Acceptance(card="C00001", paths=paths, test_ids=ids),
        done_criteria=(crit(*args),),
    )


def t_card(own: tuple[str, ...], owns: tuple[str, ...], *args: str) -> CardSpec:
    return CardSpec(
        slug="T1",
        kind=CardKind.TEST,
        title="t",
        instructions="x",
        owns_paths=owns,
        acceptance=Acceptance(card="", paths=own, test_ids=()) if own else None,
        done_criteria=(crit(*args, tests_min=1),),
    )


def plan() -> R2Plan:
    return R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )


@pytest.fixture
def repo(tmp_path: Path):
    return make_canonical(tmp_path)


@pytest.fixture
def tmp_dir(tmp_path: Path) -> Path:
    d = tmp_path / "r2"
    d.mkdir()
    return d


def build_check(
    repo, tmp_dir, *, base: dict, t_files: dict, ap: tuple, carried: tuple, card: CardSpec, impl=None
):
    """A build's attempt check: T's result pinned under ``ap``, the build carrying ``carried``."""
    base_tree = mktree(repo, base)
    base_c = commit(repo, base_tree)
    full = acceptance.pin(
        repo,
        card_id="C00001",
        base_commit=base_c,
        test_result_tree=mktree(repo, t_files, base=base_tree),
        acceptance_paths=ap,
    )
    pin = acceptance.narrow(full, carried)
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    cand = mktree(repo, {"calc.py": impl or CALC_WITH_MUL}, base=start)
    return pipeline.run_checks(
        repo,
        card=card,
        r2=plan(),
        base_tree=base_tree,
        from_tree=start,
        candidate_tree=cand,
        acceptance_paths=ap,
        job_id="A1",
        tmp_dir=tmp_dir,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
    )


def red_check(repo, tmp_dir, *, base: dict, t_files: dict, card: CardSpec, required, build_tests=()):
    base_tree = mktree(repo, base)
    result = mktree(repo, t_files, base=base_tree)
    return pipeline.run_checks(
        repo,
        card=card,
        r2=plan(),
        base_tree=base_tree,
        from_tree=base_tree,
        candidate_tree=result,
        acceptance_paths=card.owns_paths,
        job_id="A1",
        tmp_dir=tmp_dir,
        baseline_cache={},
        required_test_ids=required,
        full_test=FULL,
        phase="attempt",
        build_tests=build_tests,
    )


# --------------------------------------------------------------------------- U1: placeable ids

#: Real pytest (xunit1) output for a failing doctest text file.
DOCTEST_JUNIT = (
    b'<?xml version="1.0" encoding="utf-8"?><testsuites name="pytest tests"><testsuite name="pytest" '
    b'errors="0" failures="1" skipped="0" tests="1"><testcase classname="tests.acceptance.helpers.testx.txt" '
    b'name="testx.txt" file="tests/acceptance/helpers/testx.txt" line="0" time="0.000">'
    b'<failure message="001 &gt;&gt;&gt; 1+1">x</failure></testcase></testsuite></testsuites>'
)


def test_a_doctest_text_case_is_named_by_its_file() -> None:
    (case,) = parse_junit(DOCTEST_JUNIT).cases
    assert case.id == "tests/acceptance/helpers/testx.txt::testx.txt"


# --------------------------------------------------------------------------- U0: build check


@pytest.mark.parametrize(
    "arg", ["tests/acceptance/a/test_mul.py", "tests/acceptance/a/test_mul.py::test_mul"]
)
def test_a_red_unlisted_test_under_the_builds_path_holds_the_card_instead_of_riding_to_main(
    repo, tmp_dir, arg
) -> None:
    card = build("B1", (A,), ("test_mul",), arg)
    files = {"tests/acceptance/a/test_mul.py": MUL, "tests/acceptance/a/test_cross.py": CROSS}
    r = build_check(repo, tmp_dir, base=BASE, t_files=files, ap=(A,), carried=(A,), card=card)
    assert not r.ok and r.stage is Stage.FULL_TEST
    assert r.card_problem and r.infra_error.startswith(PINNED_TEST_RED_KO)
    assert "tests/acceptance/a/test_cross.py::test_cross" in r.infra_error
    assert r.acceptance is not None and r.acceptance.ok  # the build's own criteria passed


def test_the_same_build_without_the_cross_test_passes(repo, tmp_dir) -> None:
    card = build("B1", (A,), ("test_mul",), "tests/acceptance/a/test_mul.py")
    files = {"tests/acceptance/a/test_mul.py": MUL}
    r = build_check(repo, tmp_dir, base=BASE, t_files=files, ap=(A,), carried=(A,), card=card)
    assert r.ok, r.handoff_ko()


def test_a_build_breaking_an_unchanged_base_test_is_still_a_strike(repo, tmp_dir) -> None:
    card = build("B1", (A,), ("test_mul",), "tests/acceptance/a")
    files = {"tests/acceptance/a/test_mul.py": MUL}
    r = build_check(
        repo, tmp_dir, base=BASE, t_files=files, ap=(A,), carried=(A,), card=card, impl=CALC_BROKEN_ADD
    )
    assert not r.ok and r.stage is Stage.FULL_TEST and not r.card_problem
    assert "regression" in {f.code for f in r.failures}


def test_a_red_shared_doctest_the_build_carries_holds_the_card(repo, tmp_dir) -> None:
    """U1: helpers/testroundtrip.txt (pytest's default doctest glob) is not a test by
    name, so every build carries it; T1's criteria never ran it."""
    card = build("B1", (A,), ("test_mul",), "tests/acceptance/a")
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/testroundtrip.txt": DOC,
    }
    r = build_check(repo, tmp_dir, base=BASE, t_files=files, ap=(H, A, B), carried=(A, H), card=card)
    assert r.card_problem, r.handoff_ko()
    assert "tests/acceptance/helpers/testroundtrip.txt" in r.infra_error


def test_a_renamed_base_test_in_the_pin_holds_the_build_instead_of_striking_it(repo, tmp_dir) -> None:
    """U7 backstop: the pin replaced a base-passing test the build must keep (§8.1 item 4)."""
    card = build("B1", (A,), ("test_mul",), "tests/acceptance/a")
    base = {**BASE, OLD_FILE: OLD}
    renamed = OLD.replace(b"test_add_old_name", b"test_add_two") + b"\n\n" + MUL
    r = build_check(repo, tmp_dir, base=base, t_files={OLD_FILE: renamed}, ap=(A,), carried=(A,), card=card)
    assert r.card_problem and "test_add_old_name" in r.infra_error


def test_an_end_to_end_cards_unlisted_red_test_holds_it_at_merge(repo, tmp_dir) -> None:
    e2e = CardSpec(
        slug="E2E",
        kind=CardKind.TEST,
        title="flow",
        instructions="x",
        owns_paths=("tests/e2e/**",),
        acceptance=Acceptance(card="E2E", paths=("tests/e2e/**",), test_ids=("test_flow",)),
        done_criteria=(crit("tests/e2e/test_flow.py"),),
        end_to_end=True,
    )
    base_tree = mktree(repo, {**BASE, "calc.py": CALC_WITH_MUL})
    base_c = commit(repo, base_tree)
    flow = b"def test_flow():\n    from calc import mul\n\n    assert mul(2, 2) == 4\n"
    extra = b"def test_extra():\n    from subm import sub\n\n    assert sub(2, 1) == 1\n"
    result = mktree(repo, {"tests/e2e/test_flow.py": flow, "tests/e2e/test_extra.py": extra}, base=base_tree)
    e2e_paths = ("tests/e2e/**",)
    pin = acceptance.pin(
        repo, card_id="C00009", base_commit=base_c, test_result_tree=result, acceptance_paths=e2e_paths
    )
    r = pipeline.run_checks(
        repo,
        card=e2e,
        r2=plan(),
        base_tree=base_tree,
        from_tree=base_tree,
        candidate_tree=result,
        acceptance_paths=("tests/e2e/**",),
        job_id="M1",
        tmp_dir=tmp_dir,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
        phase="merge",
    )
    assert r.card_problem and "tests/e2e/test_extra.py" in r.infra_error


def report(infra_error: str) -> pipeline.CheckReport:
    return pipeline.CheckReport(
        ok=False, stage=Stage.ACCEPTANCE, kind=CardKind.BUILD, infra_error=infra_error
    )


def test_card_problem_covers_the_earlier_card_problems() -> None:
    for text in (pipeline.CRITERION_TEST_PATH_KO, pipeline.CRITERION_TESTS_MIN_KO, PINNED_TEST_RED_KO):
        r = report(text + ": x")
        assert r.card_problem
    assert not report("R2 down").card_problem


# --------------------------------------------------------------------------- red check placement

T_SHARED = t_card((H,), (A, B, H), "tests/acceptance")
BUILD_TESTS = (("B1", (A,), ("test_mul",)), ("B2", (B,), ("test_sub",)))


def test_red_check_places_a_red_shared_doctest(repo, tmp_dir) -> None:
    """U1: T1's criteria collect helpers/testroundtrip.txt; rule B now sees its file."""
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/testroundtrip.txt": DOC,
    }
    r = red_check(
        repo, tmp_dir, base=BASE, t_files=files, card=T_SHARED, required=("test_mul", "test_sub"),
        build_tests=BUILD_TESTS,
    )  # fmt: skip
    assert not r.ok and r.stage is Stage.RED_CHECK
    assert any("testroundtrip.txt" in f.detail_ko for f in r.failures)


HELPER_TEST = (
    b"import sys\nfrom pathlib import Path\n\n"
    b"sys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'helpers'))\n\n\n"
    b"def test_mul():\n    from calc import mul\n    from test_data import CASES\n\n"
    b"    for a, b, want in CASES:\n        assert mul(a, b) == want\n"
)


def test_red_check_refuses_a_test_named_helper_with_no_tests(repo, tmp_dir) -> None:
    """U6: helpers/test_data.py holds data only; no build would carry it."""
    files = {
        "tests/acceptance/a/test_mul.py": HELPER_TEST,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/test_data.py": b"CASES = [(2, 3, 6), (4, 4, 16)]\n",
    }
    r = red_check(
        repo, tmp_dir, base=BASE, t_files=files, card=T_SHARED, required=("test_mul", "test_sub"),
        build_tests=BUILD_TESTS,
    )  # fmt: skip
    assert not r.ok
    (msg,) = [f.detail_ko for f in r.failures if "test_data.py" in f.detail_ko]
    assert "이름" in msg


def test_red_check_still_leaves_a_red_shared_test_file_behind(repo, tmp_dir) -> None:
    """T2/T4 unchanged: a test-named shared file holding a red test is not carried, no strike."""
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/test_both.py": CROSS.replace(b"test_cross", b"test_both"),
    }
    r = red_check(
        repo, tmp_dir, base=BASE, t_files=files, card=T_SHARED, required=("test_mul", "test_sub"),
        build_tests=BUILD_TESTS,
    )  # fmt: skip
    assert r.ok, r.handoff_ko()


# --------------------------------------------------------------------------- U6: carried data


def _card(cid: str, kind: CardKind, acc: Acceptance) -> Card:
    spec = CardSpec(slug=cid, kind=kind, title=cid, instructions="x", owns_paths=(), acceptance=acc)
    return Card(id=cid, goal_id="G1", repo_id="R1", lineage_id="L" + cid, spec=spec, state=CardState.WAITING)


@pytest.mark.parametrize(
    ("path", "test"),
    [
        ("tests/acceptance/helpers/cases.spec.json", False),
        ("tests/acceptance/helpers/settings.test.json", False),
        ("tests/acceptance/helpers/x.spec.ts", True),
        ("tests/acceptance/helpers/x.test.ts.snap", True),
        ("tests/acceptance/helpers/test_data.py", True),
    ],
)
def test_runs_as_test_reads_js_names_only_on_code(path: str, test: bool) -> None:
    assert runs_as_test(path) is test


def test_spec_named_case_data_is_carried_with_every_build() -> None:
    from orch.acceptance import Pin
    from orch.manager.schedule import build_card_pin

    t1 = _card("T1", CardKind.TEST, Acceptance(card="", paths=("t/**",), test_ids=()))
    b1 = _card("B1", CardKind.BUILD, Acceptance(card="T1", paths=("t/a/**",), test_ids=("test_a",)))
    b2 = _card("B2", CardKind.BUILD, Acceptance(card="T1", paths=("t/b/**",), test_ids=("test_b",)))
    files = ("t/a/test_a.py", "t/b/test_b.py", "t/helpers/cases.spec.json", "t/helpers/test_shared.py")
    full = Pin(
        card_id="T1",
        ref="refs/orch/acceptance/T1",
        commit="0" * 40,
        tree="1" * 40,
        paths=("t/**", "t/a/**", "t/b/**"),
        file_hashes={f: "h" for f in files},
    )
    p = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert set(p.file_hashes) == {"t/a/test_a.py", "t/helpers/cases.spec.json"}


# --------------------------------------------------------------------------- U7: red check

T_A = t_card((), (A,), "tests/acceptance/a")
RENAMED = OLD.replace(b"test_add_old_name", b"test_add_two") + b"\n\n" + MUL
SKIPPED = b"import pytest\n\n\n@pytest.mark.skip\n" + OLD + b"\n\n" + MUL
KEPT = OLD + b"\n\n" + MUL
#: The same id rewritten for new behaviour: red until a build implements it.
REWRITTEN = b"def test_add_old_name():\n    from calc import mul\n\n    assert mul(1, 1) == 1\n\n\n" + MUL


@pytest.mark.parametrize(
    ("body", "ok"), [(RENAMED, False), (SKIPPED, False), (KEPT, True), (REWRITTEN, True)]
)
def test_red_check_refuses_a_test_card_that_drops_a_passing_base_test(repo, tmp_dir, body, ok) -> None:
    base = {**BASE, OLD_FILE: OLD}
    r = red_check(
        repo, tmp_dir, base=base, t_files={OLD_FILE: body}, card=T_A, required=("test_mul",),
        build_tests=(("B1", (A,), ("test_mul",)),),
    )  # fmt: skip
    assert r.ok is ok, r.handoff_ko()
    if not ok:
        assert any("test_add_old_name" in f.detail_ko and "§8.1 4번" in f.detail_ko for f in r.failures)


def test_red_check_without_changed_base_files_runs_no_full_test(repo, tmp_dir) -> None:
    backend = LocalR2Backend()
    base_tree = mktree(repo, BASE)
    result = mktree(repo, {"tests/acceptance/a/test_mul.py": MUL}, base=base_tree)
    r = pipeline.run_checks(
        repo,
        card=T_A,
        r2=R2Plan(backend=backend, image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120),
        base_tree=base_tree,
        from_tree=base_tree,
        candidate_tree=result,
        acceptance_paths=(A,),
        job_id="A1",
        tmp_dir=tmp_dir,
        baseline_cache={},
        required_test_ids=("test_mul",),
        full_test=FULL,
        phase="attempt",
    )
    assert r.ok, r.handoff_ko()
    assert [j.job_id for j in backend.jobs] == ["A1-red"]
