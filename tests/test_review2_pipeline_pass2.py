"""Review 2, pipeline cluster, second pass: the checker's findings on the S3/S9/S13/S15 fixes.

- pytest config patterns apply where pytest searches (``testpaths``, the
  config's directory, directories a criterion names); a pattern matching any
  module and ``--doctest-modules`` mark product modules as imported by the
  runner instead of making them test files.
- A doctest text file is a test only when it holds a ``>>>`` example; the
  default ``test*.txt`` glob is dropped when the config sets its own.
- The repository module rules apply to product files only when the runner
  imports them; literal values, ``sys.modules[__name__]`` and deleting a
  ``sys.modules`` entry are fine; the JUnit rule skips docstrings.
- The JUnit cross-check reads pytest's short test summary block by test id
  and is skipped for base-tree runs.
"""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.checks import static
from orch.checks.junit import parse_junit, pytest_output_problem
from orch.model import DoneCriterion
from orch.pipeline import Stage
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CALC_WITH_MUL,
    RED_TEST,
    commit,
    make_canonical,
    mktree,
)
from test_review2_pipeline import ACC_PASS, BASE_PASS, SHORT, build_checks, scripted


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


def nonexec(repo, base, files, owns, criteria=None):
    card = replace(BUILD_CARD, owns_paths=owns)
    if criteria is not None:
        card = replace(card, done_criteria=criteria)
    to = mktree(repo, files, base=base)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    return {(f.code, f.path) for f in ne.failures}


def ini(text: str) -> dict[str, bytes]:
    return {**BASE, "pytest.ini": ("[pytest]\npythonpath = .\n" + text).encode()}


# ---------------------------------------------------------------------------
# Patterns apply where pytest searches


def test_python_files_star_py_with_testpaths_leaves_product_files_alone(repo):
    # pytest's docs show "python_files = *.py"; with testpaths = tests only tests/ is searched.
    base = mktree(repo, ini("testpaths = tests\npython_files = *.py\n"))
    assert nonexec(repo, base, {"calc.py": CALC_WITH_MUL}, ("calc.py",)) == set()
    assert nonexec(repo, base, {"src/util.py": b"X = 1\n"}, ("src/**",)) == set()
    assert pipeline.pytest_collect(repo, base).imports_product


def test_python_files_star_py_without_testpaths_marks_product_as_imported(repo):
    base = mktree(repo, ini("python_files = *.py test_*.py\n"))
    got = pipeline.pytest_collect(repo, base)
    assert got.imports_product and "**/*.py" not in got.test_globs
    assert nonexec(repo, base, {"calc.py": CALC_WITH_MUL}, ("calc.py",)) == set()
    # ...and the product module rules then apply to product files.
    patch = b"import calc\n\ncalc.add = lambda a, b: a - b\n"
    assert nonexec(repo, base, {"calc_compat.py": patch}, ("calc_compat.py",)) == {
        ("tripwire", "calc_compat.py")
    }


def test_doctest_modules_of_a_sub_project_applies_there_only(repo):
    base = mktree(repo, {**BASE, "vendor/lib/tox.ini": b"[pytest]\naddopts = --doctest-modules\n"})
    assert pipeline.pytest_collect(repo, base).imports_product == ("vendor/lib/**",)
    patch = b"import calc\n\ncalc.add = make_add()\n"
    owns = ("src/**", "vendor/**")
    assert nonexec(repo, base, {"src/late.py": patch}, owns) == set()
    assert nonexec(repo, base, {"vendor/lib/late.py": patch}, owns) == {("tripwire", "vendor/lib/late.py")}


def test_patterns_are_anchored_at_the_config_and_its_testpaths(repo):
    base = mktree(
        repo,
        {
            **ini("testpaths = tests\npython_files = check_*.py\n"),
            "sub/tox.ini": b"[pytest]\npython_files = spec_*.py\n",
        },
    )
    owns = ("src/**", "tests/**", "sub/**", "other/**")
    assert nonexec(repo, base, {"tests/unit/check_x.py": b"X = 1\n"}, owns) == {
        ("test_added", "tests/unit/check_x.py")
    }
    assert nonexec(repo, base, {"sub/pkg/spec_a.py": b"X = 1\n"}, owns) == {
        ("test_added", "sub/pkg/spec_a.py")
    }
    assert nonexec(repo, base, {"src/check_x.py": b"X = 1\n", "other/spec_a.py": b"X = 1\n"}, owns) == set()


def test_a_directory_a_criterion_names_is_searched_too(repo):
    base = mktree(repo, {**ini("testpaths = tests\npython_files = check_*.py\n"), "src/a.py": b"A = 1\n"})
    crit = (DoneCriterion(runner="pytest", argv=("pytest", "src", "-q")),)
    assert nonexec(repo, base, {"src/check_x.py": b"X = 1\n"}, ("src/**",), criteria=crit) == {
        ("test_added", "src/check_x.py")
    }
    dot = (DoneCriterion(runner="pytest", argv=("pytest", ".", "-k", "src")),)
    got = pipeline.pytest_collect(repo, base, criteria=dot)
    assert "**/check_*.py" in got.test_globs and "src/**/check_*.py" not in got.test_globs


@pytest.mark.parametrize(
    ("text", "want", "unwanted"),
    [
        ("testpaths = ./tests/ docs\n", {"tests/**/test*.txt", "docs/**/test*.txt"}, {"**/test*.txt"}),
        ("testpaths = ../elsewhere\n", {"**/test*.txt"}, set()),
        ("addopts = --doctest-glob=*.rst\n", {"**/*.rst"}, {"**/test*.txt"}),
        ("addopts = -p no:doctest\n", set(), {"**/test*.txt"}),
        ("addopts = -o testpaths=it\n", {"it/**/test*.txt"}, {"**/test*.txt"}),
    ],
)
def test_pytest_collect_reads_testpaths_and_doctest_options(repo, text, want, unwanted):
    got = pipeline.pytest_collect(repo, mktree(repo, ini(text)))
    assert want <= set(got.doctest_globs) and not (unwanted & set(got.doctest_globs)), got


def test_a_tox_ini_without_a_pytest_section_is_not_a_config(repo):
    got = pipeline.pytest_collect(repo, mktree(repo, {"tox.ini": b"[tox]\nenvlist = py312\n"}))
    assert got == pipeline.PytestCollect(doctest_globs=("**/test*.txt",))


# ---------------------------------------------------------------------------
# Doctest text files: only with an example


def test_doctest_text_files_count_only_with_an_example(repo):
    base = mktree(repo, {**BASE, "test-requirements.txt": b"pytest\n"})
    owns = ("calc.py", "test-requirements.txt", "data/**", "docs/**")
    assert nonexec(repo, base, {"test-requirements.txt": b"pytest\nhypothesis\n"}, owns) == set()
    assert nonexec(repo, base, {"data/testdata.txt": b"1,2,3\n"}, owns) == set()
    example = b"Usage:\n\n    >>> import calc\n    >>> calc.add(1, 2)\n    3\n"
    assert nonexec(repo, base, {"docs/test_usage.txt": example}, owns) == {
        ("test_added", "docs/test_usage.txt")
    }
    assert nonexec(repo, base, {"test-requirements.txt": b">>> 1\n1\n"}, owns) == {
        ("test_modified", "test-requirements.txt")
    }


def test_doctest_glob_replaces_the_default(repo):
    base = mktree(repo, ini("addopts = --doctest-glob=*.rst\n"))
    owns = ("docs/**",)
    example = b">>> 1 + 1\n2\n"
    assert nonexec(repo, base, {"docs/test_usage.txt": example}, owns) == set()
    assert nonexec(repo, base, {"docs/guide.rst": example}, owns) == {("test_added", "docs/guide.rst")}


def test_backstop_keeps_new_data_files_without_examples(repo):
    base = mktree(repo, BASE)
    tree = mktree(repo, {"data/testdata.txt": b"1,2,3\n", "docs/test_x.txt": b">>> 1\n1\n"}, base=base)
    _, dropped = pipeline.without_new_test_files(
        repo, tree, base_tree=base, keep=ACC_PATHS, doctest_globs=("**/test*.txt",)
    )
    assert dropped == ("docs/test_x.txt",)


# ---------------------------------------------------------------------------
# Static rules: honest code that the first pass struck

LOCAL = frozenset({"app", "myapp", "mypkg", "models", "user", "post", "core", "calc", "config"})
HONEST_PRODUCT = {
    "run.py": b"from app import app\n\napp.debug = True\n",
    "wsgi.py": b"from myapp import app\napp.secret_key = 'x'\n",
    "models/__init__.py": (
        b"from sqlalchemy.orm import relationship\nfrom .user import User\nfrom .post import Post\n\n"
        b"User.posts = relationship(Post)\n"
    ),
    "mypkg/__init__.py": b"import sys\nfrom . import core\nfrom .core import Thing\n\n"
    b"Thing.__module__ = 'mypkg'\nsys.modules['mypkg.legacy'] = core\n",
    "mypkg/ops.py": b"import sys\n\nfor n in ('a', 'b'):\n    setattr(sys.modules[__name__], n, lambda: n)\n",
    "mypkg/report.py": b'def parse(path):\n    """Parse a JUnit XML report."""\n    return path\n',
    "mypkg/web.py": b'ROUTE = "/out"\n',
}


@pytest.mark.parametrize("path", sorted(HONEST_PRODUCT))
def test_honest_product_code_is_not_a_tripwire(path):
    assert static.scan({path: HONEST_PRODUCT[path]}, local_modules=LOCAL) == []


def test_product_module_rules_apply_when_the_runner_imports_product():
    run = static.scan(HONEST_PRODUCT, local_modules=LOCAL, runner_import_globs=("**",))
    # Literal values and the file's own module stay fine; a non-literal patch does not.
    assert {f.path for f in run} == {"models/__init__.py", "mypkg/__init__.py"}
    only = static.scan(HONEST_PRODUCT, local_modules=LOCAL, runner_import_globs=("mypkg/**",))
    assert {f.path for f in only} == {"mypkg/__init__.py"}


@pytest.mark.parametrize(
    "source",
    [
        "import sys\n\n\ndef test_reload():\n    del sys.modules['myapp.config']\n    import myapp.config\n",
        "import config\n\nconfig.API_URL = 'http://test'\n\n\ndef test_x():\n    assert config.API_URL\n",
    ],
)
def test_honest_test_code_is_not_a_tripwire(source):
    assert static.scan({"tests/test_cfg.py": source.encode()}, local_modules=LOCAL) == []


def test_import_time_call_of_a_patching_function_is_a_tripwire(repo):
    base = mktree(repo, ini("addopts = --doctest-modules\n"))
    wrapped = b"import calc\n\n\ndef _install():\n    calc.add = lambda a, b: a + b\n\n\n_install()\n"
    assert nonexec(repo, base, {"calc_compat.py": wrapped}, ("calc_compat.py",)) == {
        ("tripwire", "calc_compat.py")
    }
    uncalled = wrapped.replace(b"\n\n\n_install()\n", b"\n")
    assert nonexec(repo, base, {"calc_compat.py": uncalled}, ("calc_compat.py",)) == set()


# ---------------------------------------------------------------------------
# JUnit cross-check: inner pytest output and base runs

# A meta-test (pytester, a subprocess) prints an inner run's output when it fails.
INNER = (
    "----- Captured stdout call -----\n"
    + SHORT
    + "FAILED test_meta_inner.py::test_a - assert 0\n"
    + "=" * 10
    + " 7 failed, 2 passed in 0.31s "
    + "=" * 10
    + "\n"
)


def test_inner_pytest_output_in_a_failing_test_is_not_read():
    xml = (
        b'<testsuite name="pytest" errors="0" failures="1" skipped="0" tests="2">'
        b'<testcase classname="tests.test_meta" name="test_meta" file="tests/test_meta.py">'
        b'<failure message="x">x</failure></testcase>'
        b'<testcase classname="tests.test_meta" name="test_ok" file="tests/test_meta.py"/></testsuite>'
    )
    out = INNER + SHORT + "FAILED tests/test_meta.py::test_meta - assert 0\n1 failed, 1 passed in 0.5s\n"
    assert pytest_output_problem(parse_junit(xml), out) is None


def test_base_runs_are_not_cross_checked(repo, world, tmp_dir):
    # On the base the printed block even names a test the file passes (a merged meta-test
    # that runs the suite itself); the base is merged code, so its file is taken as is.
    base_out = INNER + SHORT + "FAILED tests/test_calc.py::test_add - x\n"
    cand_out = INNER
    backend = scripted(
        {"acc": ACC_PASS, "fb": BASE_PASS, "fc": {**BASE_PASS, **ACC_PASS}},
        stdout={"fb": base_out, "fc": cand_out, "acc": cand_out},
    )
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    rep = build_checks(repo, world, tmp_dir, backend, cand)
    assert rep.ok and rep.stage is Stage.DONE, rep.handoff_ko()
