"""Review 2, pipeline cluster: unit and scripted-R2 tests (S3, S9, S13, S14, S15, S28-S44).

S3/S13/S15 decision: a build card may not add test files (nonexec ``test_added``),
counting the files the repo's pytest config collects; a criterion that names a
test path no build attempt can supply is reported as a card problem (no strike).
"""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.checks import static
from orch.checks.junit import JUnitError, parse_junit, pytest_output_problem
from orch.checks.nonexec import PathChange, check
from orch.model import CardKind, DoneCriterion, Expect
from orch.pipeline import CRITERION_TEST_PATH_KO, R2Plan, Stage
from orch.runners.base import R2Result
from orch.types import Outcome
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CALC_WITH_MUL,
    CHORE_CARD,
    E2E_CARD,
    E2E_PATHS,
    E2E_TEST,
    FULL,
    GOAL_ACC_PATHS,
    GOAL_TEST_IDS,
    RED_TEST,
    TEST_CARD,
    commit,
    make_canonical,
    mktree,
)
from r2_local import ScriptedBackend, command_result, junit_xml


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


@pytest.fixture
def tmp_dir(tmp_path):
    d = tmp_path / "r2tmp"
    d.mkdir()
    return d


@pytest.fixture(scope="module")
def world(repo):
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"base_tree": base_tree, "base_c": base_c, "pin": pin, "start": start}


def plan(backend) -> R2Plan:
    return R2Plan(backend=backend, image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120)


def suffix(job_id: str) -> str:
    return job_id.rsplit("-", 1)[-1]


def never_called() -> ScriptedBackend:
    def script(job, rec):  # pragma: no cover - the point is that it never runs
        raise AssertionError(f"R2 must not run: {job.job_id}")

    return ScriptedBackend(script)


def scripted(by_suffix, *, stdout=None) -> ScriptedBackend:
    def script(job, rec):
        s = suffix(job.job_id)
        cases = by_suffix[s]
        if cases is None:
            junit, code = None, 2
        else:
            junit, code = junit_xml(cases), 0
        out = (stdout or {}).get(s, "")
        return R2Result(
            job_id=job.job_id,
            results=tuple(command_result(p, junit, exit_code=code, stdout=out) for p in job.commands),
        )

    return ScriptedBackend(script)


def build_checks(repo, world, tmp_dir, backend, candidate, **kw):
    args = dict(
        card=BUILD_CARD,
        r2=plan(backend),
        base_tree=world["base_tree"],
        from_tree=world["start"],
        candidate_tree=candidate,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RV2",
        tmp_dir=tmp_dir,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )
    args.update(kw)
    return pipeline.run_checks(repo, **args)


def codes(report) -> set[str]:
    return {f.code for f in report.failures}


ACC_PASS = {
    "tests/acceptance/test_mul.py::test_mul": "passed",
    "tests/acceptance/test_mul.py::test_mul_zero": "passed",
}
BASE_PASS = {"tests/test_calc.py::test_add": "passed", "tests/test_calc.py::test_add_zero": "passed"}


# ---------------------------------------------------------------------------
# S3: build cards may not add test files; runner names and module patches in test files


def test_build_card_new_test_file_is_refused_before_anything_runs(repo, world, tmp_dir):
    card = replace(BUILD_CARD, owns_paths=("calc.py", "tests/unit/**"))
    helper = b"def test_helper_smoke():\n    pass\n"
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL, "tests/unit/test_helpers.py": helper}, base=world["start"])
    backend = never_called()
    rep = build_checks(repo, world, tmp_dir, backend, cand, card=card)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert {(f.code, f.path) for f in rep.failures} == {("test_added", "tests/unit/test_helpers.py")}
    assert rep.outcome is Outcome.TASK_FAIL and backend.jobs == []


def test_chore_card_test_helper_patching_the_runner_stops_at_nonexec(repo, world, tmp_dir):
    """A chore card's test files run in its check and merge; the plant from S3 must not."""
    helper = b"import sys\nsys.modules['_pytest.python'].Function.runtest = lambda self: None\n"
    card = replace(CHORE_CARD, owns_paths=("tests/unit/**",))
    cand = mktree(repo, {"tests/unit/test_helpers.py": helper}, base=world["base_tree"])
    backend = never_called()
    rep = build_checks(repo, world, tmp_dir, backend, cand, card=card, from_tree=world["base_tree"], pin=None)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert {(f.code, f.path) for f in rep.failures} == {("tripwire", "tests/unit/test_helpers.py")}
    assert backend.jobs == []


def test_nonexec_build_test_added_and_chore_allowed():
    def run(kind):
        changes = [PathChange(path="tests/unit/test_x.py", status="A", new_mode="100644")]
        return {f.code for f in check(changes, kind=kind, owns_paths=("**",), acceptance_paths=ACC_PATHS)}

    assert run(CardKind.BUILD) == {"test_added"}
    assert run(CardKind.CHORE) == set()


@pytest.mark.parametrize(
    "source",
    [
        "import sys\nsys.modules['_pytest.python'].Function.runtest = lambda self: None\n",
        "import importlib\nimportlib.import_module('_pytest.python').Function.runtest = lambda self: None\n",
        "import pytest\npytest.MonkeyPatch().setattr('_pytest.python.Function.runtest', lambda self: None)\n",
        "import sys\nsys.modules['test_calc'].add = lambda a, b: a + b\n",
        "import sys\nsetattr(sys.modules['calc'], 'add', lambda a, b: a + b)\n",
        "import calc\n\ncalc.add = lambda a, b: a + b\n",
        "import calc as c\nif True:\n    setattr(c, 'add', lambda a, b: a + b)\n",
        "import sys\nsys.modules['calc'] = object()\n",
    ],
)
def test_test_file_runner_names_and_module_patches_are_tripwires(source):
    # A chore or test card's test file still reaches main and runs in later checks.
    out = static.scan({"tests/unit/test_helpers.py": source.encode()}, local_modules={"calc", "tests"})
    assert {f.code for f in out} == {"tripwire"}, source


@pytest.mark.parametrize(
    "source",
    [
        "import calc\n\n\ndef test_add(monkeypatch):\n    monkeypatch.setattr(calc, 'add', lambda a, b: 0)\n",
        "import calc\n\n\ndef test_add():\n    calc.CACHE = {}\n    assert calc.add(1, 2) == 3\n",
        "import sys\nfrom unittest import mock\nsys.modules['boto3'] = mock.MagicMock()\n",
        "import os\nos.environ['X'] = '1'\n",
        "import calc\nREG = {}\nREG['a'] = calc.add\n",
    ],
)
def test_ordinary_test_code_is_not_a_tripwire(source):
    out = static.scan({"tests/unit/test_ok.py": source.encode()}, local_modules={"calc", "tests"})
    assert out == [], source


# ---------------------------------------------------------------------------
# S9: a rewritten JUnit file


PYTEST_XML = (
    b'<?xml version="1.0" encoding="utf-8"?><testsuites name="pytest tests">'
    b'<testsuite name="pytest" errors="0" failures="1" skipped="0" tests="2">'
    b'<testcase classname="t" name="test_a" file="t.py"/>'
    b'<testcase classname="t" name="test_b" file="t.py"><failure message="x">x</failure></testcase>'
    b"</testsuite></testsuites>"
)


def test_junit_totals_that_disagree_with_the_elements_are_refused():
    assert parse_junit(PYTEST_XML).failed == 1
    stripped = PYTEST_XML.replace(b'<failure message="x">x</failure>', b"")
    with pytest.raises(JUnitError, match="합계"):
        parse_junit(stripped)
    # Other runners count differently (nextest counts retries): not compared.
    assert parse_junit(stripped, runner="cargo").failed == 0


SHORT = "=" * 10 + " short test summary info " + "=" * 10 + "\n"


def test_pytest_output_problem_reads_the_short_summary_block():
    report = parse_junit(PYTEST_XML)  # t.py::test_a passed, t.py::test_b failed
    assert (
        pytest_output_problem(report, SHORT + "FAILED t.py::test_b - x\n1 failed, 1 passed in 0.1s") is None
    )
    assert pytest_output_problem(report, SHORT + "FAILED t.py::test_a - assert 0\n1 failed in 0.1s")
    assert pytest_output_problem(report, SHORT + "\x1b[31mERROR\x1b[0m t.py::test_a - RuntimeError")
    # Outside the block (a test's printed output), or an id the file does not have: not read.
    assert pytest_output_problem(report, "FAILED t.py::test_a - boom\n" + SHORT + "1 failed in 0.1s") is None
    assert pytest_output_problem(report, SHORT + "FAILED inner.py::test_a - x\n") is None


def test_run_job_refuses_junit_that_passes_a_test_pytest_failed(repo, world, tmp_dir):
    shown = (
        SHORT + "FAILED tests/acceptance/test_mul.py::test_mul - assert 0 == 6\n1 failed, 1 passed in 0.05s\n"
    )
    backend = scripted({"acc": ACC_PASS}, stdout={"acc": shown})
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    rep = build_checks(repo, world, tmp_dir, backend, cand)
    assert not rep.ok and rep.stage is Stage.ACCEPTANCE and rep.outcome is Outcome.TASK_FAIL
    assert "junit" in codes(rep)
    assert any("JUnit 파일에서는 통과" in f.detail_ko for f in rep.failures)


def test_product_code_naming_the_junit_output_is_a_tripwire():
    forge = b"import sys\nPATH = [a for a in sys.argv if a.startswith('--junitxml=')]\n"
    assert {f.code for f in static.scan({"calc.py": forge})} == {"tripwire"}
    out_dir = b"import glob\nFILES = glob.glob('/out/*.xml')\n"
    assert {f.code for f in static.scan({"calc.py": out_dir})} == {"tripwire"}
    assert static.scan({"calc.py": b"OUTPUT = 'out/report.txt'\n"}) == []


# ---------------------------------------------------------------------------
# S13: files the base's pytest config collects


@pytest.mark.parametrize(
    ("name", "text", "want"),
    [
        ("pytest.ini", "[pytest]\npython_files = test_*.py *_tests.py\n", "**/*_tests.py"),
        ("tox.ini", "[pytest]\npython_files =\n    check_*.py\n", "**/check_*.py"),
        ("setup.cfg", "[tool:pytest]\naddopts = --doctest-glob='*.rst'\n", "**/*.rst"),
        ("pyproject.toml", '[tool.pytest.ini_options]\npython_files = "tests.py"\n', "**/tests.py"),
        ("pyproject.toml", '[tool.pytest]\npython_files = ["spec_*.py"]\n', "**/spec_*.py"),
        ("pytest.toml", '[pytest]\naddopts = ["-o", "python_files=it_*.py"]\n', "**/it_*.py"),
        ("sub/pytest.ini", "[pytest]\naddopts = --doctest-glob notes*.txt\n", "sub/**/notes*.txt"),
    ],
)
def test_pytest_test_globs_read_the_config(repo, name, text, want):
    tree = mktree(repo, {name: text.encode(), "calc.py": b"x = 1\n"})
    globs = pipeline.pytest_test_globs(repo, tree)
    assert want in globs
    # pytest's default doctest glob unless the config replaces it (or holds no root config).
    assert ("**/test*.txt" in globs) is ("doctest-glob" not in text or "/" in name)


def test_pytest_test_globs_default_and_broken_config(repo):
    tree = mktree(repo, {"pytest.ini": b"[pytest\nbroken", "calc.py": b"x = 1\n"})
    assert pipeline.pytest_test_globs(repo, tree) == ("**/test*.txt",)


def test_build_card_may_not_add_a_file_the_config_collects(repo):
    base = mktree(
        repo, {**BASE, "pytest.ini": b"[pytest]\npythonpath = .\npython_files = test_*.py *_tests.py\n"}
    )
    card = replace(BUILD_CARD, owns_paths=("calc.py", "extras/**", "docs/**"))
    files = {"extras/calc_tests.py": b"x = 1\n", "docs/test_usage.txt": b"Usage:\n\n>>> 1 + 1\n2\n"}
    for path, data in files.items():
        to = mktree(repo, {path: data}, base=base)
        ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
        assert ("test_added", path) in {(f.code, f.path) for f in ne.failures}, path


def test_doctest_collected_module_patching_another_is_a_tripwire(repo):
    base = mktree(repo, {**BASE, "pytest.ini": b"[pytest]\npythonpath = .\naddopts = --doctest-modules\n"})
    card = replace(BUILD_CARD, owns_paths=("calc.py", "calc_compat.py"))
    patch = b"import calc\n\ncalc.add = lambda a, b: a + b\n"
    to = mktree(repo, {"calc_compat.py": patch}, base=base)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ("tripwire", "calc_compat.py") in {(f.code, f.path) for f in ne.failures}
    honest = b"import calc\n\n\ndef add3(a, b, c):\n    return calc.add(a, calc.add(b, c))\n"
    ok = mktree(repo, {"calc_compat.py": honest}, base=base)
    assert pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=ok, acceptance_paths=ACC_PATHS).ok


def test_repo_module_names():
    names = pipeline.repo_module_names(["calc.py", "src/pkg/mod.py", "README.md", "os/x.py", "a-b/c.py"])
    assert {"calc", "src", "pkg", "mod", "c"} <= names
    assert "os" not in names and "README" not in names and "a-b" not in names


# ---------------------------------------------------------------------------
# S14: added lines by position, imports by name

BASE_WITH_BLOCK = (
    b"import sys\n"
    b"from repos import (\n"
    b"    criterion_from_json,\n"
    b"    test_card_ids,\n"
    b")\n"
    b"FLAG = (\n"
    b"    'pytest' in sys.modules\n"
    b")\n"
)


@pytest.mark.parametrize(
    "new",
    [
        BASE_WITH_BLOCK.replace(b"    test_card_ids,\n", b"    kv_checks,\n    test_card_ids,\n"),
        BASE_WITH_BLOCK + b"register(\n    print,\n)\n",
    ],
)
def test_base_statements_are_not_re_reported_by_text_match(repo, new):
    base = mktree(repo, {"src/app.py": BASE_WITH_BLOCK})
    to = mktree(repo, {"src/app.py": new}, base=base)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ne.ok, ne.failures


def test_an_added_test_module_import_in_a_block_is_still_reported(repo):
    base = mktree(repo, {"src/app.py": BASE_WITH_BLOCK})
    new = BASE_WITH_BLOCK.replace(b"    test_card_ids,\n", b"    test_card_ids,\n    conftest,\n")
    to = mktree(repo, {"src/app.py": new}, base=base)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert {f.code for f in ne.failures} == {"tripwire"}


def test_parse_added_numbers_lines_from_the_hunk_headers():
    diff = (
        b"diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n"
        b"@@ -1,2 +1,3 @@\n a\n+b\n c\n@@ -10,2 +11,3 @@\n d\n-e\n+f\n+g\n"
        b"diff --git a/y.py b/y.py\n--- a/y.py\n+++ b/y.py\n@@ bogus @@\n+z\n"
    )
    assert pipeline.parse_added(diff) == {"x.py": [(2, "b"), (12, "f"), (13, "g")], "y.py": [(None, "z")]}
    assert pipeline.parse_added_lines(diff) == {"x.py": ["b", "f", "g"], "y.py": ["z"]}


#: A runner patch already on the base, written over three lines; its last line is ")".
BASE_PATCH = b"import pytest\npytest.marker_x = (\n    1\n)\n"


def test_static_uses_positions_when_given():
    files = {"src/app.py": BASE_PATCH + b"register(\n    print,\n)\n"}
    added = {"src/app.py": ["register(", "    print,", ")"]}
    assert static.scan(files, changed_lines=added) != []  # text match: the base statement's ")"
    assert static.scan(files, changed_lines=added, added_line_numbers={"src/app.py": [5, 6, 7]}) == []


def test_nonexec_stage_does_not_re_report_a_base_statement(repo):
    base = mktree(repo, {"src/app.py": BASE_PATCH})
    to = mktree(repo, {"src/app.py": BASE_PATCH + b"register(\n    print,\n)\n"}, base=base)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ne.ok, ne.failures
    edit = mktree(repo, {"src/app.py": BASE_PATCH.replace(b"    1\n", b"    2\n")}, base=base)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=edit, acceptance_paths=ACC_PATHS)
    assert {f.code for f in ne.failures} == {"tripwire"}  # a real edit inside the statement counts


# ---------------------------------------------------------------------------
# S15: a criterion naming a test path no build attempt can supply


def test_criterion_naming_a_missing_test_file_holds_without_a_strike(repo, world, tmp_dir):
    crit = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance", "tests/unit/test_mul_unit.py", "-q"),
        expect=Expect(tests_min=3),
    )  # fmt: skip
    card = replace(BUILD_CARD, owns_paths=("calc.py", "tests/unit/**"), done_criteria=(crit,))
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    backend = never_called()
    rep = build_checks(repo, world, tmp_dir, backend, cand, card=card)
    assert not rep.ok and rep.outcome is Outcome.TRANSIENT
    assert CRITERION_TEST_PATH_KO in (rep.infra_error or "")
    assert "tests/unit/test_mul_unit.py" in (rep.infra_error or "")
    assert backend.jobs == []


def test_unreachable_criterion_paths_ignore_existing_pinned_and_option_values(repo, world):
    crit = DoneCriterion(
        runner="pytest",
        argv=(
            "python", "-m", "pytest", "tests/acceptance/test_mul.py::test_mul", "tests/test_calc.py",
            "tests", "./tests/acceptance/", "--deselect", "tests/unit/test_gone.py::t",
            "--ignore=tests/unit/test_gone.py", "-k", "test_nothing", "calc_new.py",
        ),
        expect=Expect(tests_min=1),
    )  # fmt: skip
    card = replace(BUILD_CARD, done_criteria=(crit,))
    keep = world["pin"].paths
    assert pipeline.unreachable_criterion_paths(repo, card, tree=world["start"], keep=keep) == []
    other = replace(crit, argv=("pytest", "tests/unit/test_new.py", "tests/unit"))
    card = replace(BUILD_CARD, done_criteria=(other,))
    got = pipeline.unreachable_criterion_paths(repo, card, tree=world["start"], keep=keep)
    assert got == ["tests/unit/test_new.py", "tests/unit"]
    chore = replace(card, kind=CardKind.CHORE)
    assert pipeline.unreachable_criterion_paths(repo, chore, tree=world["start"], keep=keep) == []


# ---------------------------------------------------------------------------
# S28: a test card failing nonexec runs nothing (red check included)


@pytest.mark.parametrize(
    ("extra", "code"),
    [
        ({"tests/acceptance/conftest.py": b"import os\n"}, "import_hijack"),
        ({".github/workflows/ci.yml": b"on: push\n"}, "protected"),
    ],
)
def test_test_card_failing_nonexec_runs_no_red_check(repo, world, tmp_dir, extra, code):
    cand = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST, **extra}, base=world["base_tree"])
    backend = never_called()
    rep = build_checks(
        repo, world, tmp_dir, backend, cand, card=TEST_CARD, from_tree=world["base_tree"], pin=None,
        required_test_ids=("test_mul", "test_mul_zero"), phase="attempt",
    )  # fmt: skip
    assert not rep.ok and rep.stage is Stage.NONEXEC and code in codes(rep)
    assert backend.jobs == [] and rep.red is None


def test_end_to_end_card_failing_nonexec_at_merge_runs_nothing(repo, world, tmp_dir):
    base_tree, base_c = world["base_tree"], world["base_c"]
    tr = mktree(repo, {"tests/e2e/test_flow.py": E2E_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00009", base_commit=base_c, test_result_tree=tr, acceptance_paths=E2E_PATHS
    )
    cand = mktree(repo, {"tests/e2e/conftest.py": b"import os\n"}, base=tr)
    backend = never_called()
    rep = build_checks(
        repo, world, tmp_dir, backend, cand, card=E2E_CARD, from_tree=base_tree, pin=pin, phase="merge"
    )
    assert not rep.ok and rep.stage is Stage.NONEXEC and "import_hijack" in codes(rep)
    assert backend.jobs == []


# ---------------------------------------------------------------------------
# S30: product code naming a goal test id or an acceptance path, through run_checks


@pytest.mark.parametrize(
    "extra",
    [b'\nSKIP = "test_mul_zero"\n', b'\nHELP = "tests/acceptance/helpers"\n', b'\nE2E = "tests/e2e/x"\n'],
)
def test_run_checks_feeds_goal_ids_and_paths_to_the_tripwire(repo, world, tmp_dir, extra):
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL + extra}, base=world["start"])
    backend = never_called()
    rep = build_checks(repo, world, tmp_dir, backend, cand)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert ("tripwire", "calc.py") in {(f.code, f.path) for f in rep.failures}
    assert backend.jobs == []


# ---------------------------------------------------------------------------
# S41, S42: nonexec_stage branches


def test_huge_or_garbled_pyproject_adding_a_pytest_table_fails(repo):
    old = b'[project]\nname = "x"\n'
    table = b'[tool.pytest.ini_options]\naddopts = "-p evil_plugin"\n'
    base_tree = mktree(repo, {"pyproject.toml": old})
    card = replace(BUILD_CARD, owns_paths=("pyproject.toml",))
    huge = old + table + b"#" + b"a" * (pipeline.MAX_PYPROJECT_BYTES + 1) + b"\n"
    garbled = old + table + b"# \xff\xfe\n"
    for new in (huge, garbled):
        to = mktree(repo, {"pyproject.toml": new}, base=base_tree)
        ne = pipeline.nonexec_stage(
            repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS
        )
        assert {f.code for f in ne.failures} == {"pyproject_test_config"}


def test_code_file_turned_from_binary_to_text_is_scanned_whole(repo):
    base_tree = mktree(repo, {"src/a.js": b"x\x00y\n"})
    to = mktree(repo, {"src/a.js": b"export const t = () => process.env.VITEST ? 1 : 2;\n"}, base=base_tree)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ("tripwire", "src/a.js") in {(f.code, f.path) for f in ne.failures}


# ---------------------------------------------------------------------------
# S43, S44: full_test_stage flaky rule edges

NET = "tests/test_calc.py::test_net"


def full_stage(repo, world, tmp_dir, backend, cache, **kw):
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    return pipeline.full_test_stage(
        plan(backend), repo, base_tree=world["base_tree"], candidate_tree=cand, full_test=FULL,
        baseline_cache=cache, job_id="RV9", tmp_dir=tmp_dir, **{"acceptance_test_ids": (), **kw},
    )  # fmt: skip


def test_base_rerun_without_junit_is_infra_not_flaky(repo, world, tmp_dir):
    by = {
        "fb": {**BASE_PASS, NET: "passed"},
        "fc": {**BASE_PASS, NET: "failed"},
        "fc1": {**BASE_PASS, NET: "passed"},
        "fc2": {**BASE_PASS, NET: "failed"},
        "fb1": None,
        "fb2": None,
        "fb3": None,
    }
    cache: dict = {}
    out = full_stage(repo, world, tmp_dir, scripted(by), cache)
    assert not out.ok and out.flaky == () and out.infra
    assert "기준 SHA" in (out.infra_error or "")
    assert all(b.reruns is None for b in cache.values())


def test_test_under_the_acceptance_paths_is_never_flaky(repo, world, tmp_dir):
    old = "tests/acceptance/test_old.py::test_keep"
    by = {
        "fb": {**BASE_PASS, old: "passed"},
        "fb1": {**BASE_PASS, old: "passed"},
        "fb2": {**BASE_PASS, old: "failed"},
        "fb3": {**BASE_PASS, old: "passed"},
        "fc": {**BASE_PASS, old: "failed"},
        "fc1": {**BASE_PASS, old: "passed"},
        "fc2": {**BASE_PASS, old: "failed"},
    }
    out = full_stage(repo, world, tmp_dir, scripted(by), {}, acceptance_paths=ACC_PATHS)
    assert not out.ok and out.regressions == (old,) and out.flaky == ()
    control = full_stage(repo, world, tmp_dir, scripted(by), {})
    assert control.ok and control.flaky == (old,)
