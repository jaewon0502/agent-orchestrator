"""Review round 4, cluster shadow-static: U2 (adding a stdlib-named module), U8 (a method
replaced on an instance of a repository class), U9 (functions named like tests) and U15
(the format name "junitxml")."""

from __future__ import annotations

import sys
from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch import protected as prot
from orch.checks import nonexec, static
from orch.model import Acceptance, CardKind, CardSpec, DoneCriterion, Expect
from orch.pipeline import R2Plan, Stage
from pipeline_fixtures import ACC_PATHS, BASE, BUILD_CARD, FULL, commit, make_canonical, mktree
from r2_local import LocalR2Backend


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


def _ne(repo, base_files, files, owns, *, kind=CardKind.BUILD):
    base = mktree(repo, base_files)
    to = mktree(repo, files, base=base)
    card = replace(BUILD_CARD, kind=kind, owns_paths=owns)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    return {(f.code, f.path) for f in ne.failures}


# ---------------------------------------------------------------------------
# U2: a new root or src/ module with a standard library name

#: Names a test may import as its oracle, or that a standard module it loads imports
#: (unittest.mock imports asyncio). None of them is imported by the R2 runner itself.
NEW_STDLIB = [
    "statistics.py",
    "fractions.py",
    "asyncio/__init__.py",
    "sqlite3/__init__.py",
    "queue.py",
    "secrets.py",
    "hmac.py",
    "zoneinfo/__init__.py",
    "pickle.py",
    "src/statistics.py",
    "src/asyncio/__init__.py",
    "src/calendar.py",
    "CProfile.py",  # case-insensitive file systems
]


@pytest.mark.parametrize("path", NEW_STDLIB)
def test_root_and_src_modules_with_a_stdlib_name_are_stdlib_modules(path):
    assert prot.is_stdlib_module(path)


@pytest.mark.parametrize(
    "path",
    [
        "pkg/statistics.py",
        "src/pkg/queue.py",
        "src/app/asyncio/__init__.py",
        "stats.py",
        "test.py",  # the stdlib's regression test package is not in the name list
        "__init__.py",
        "__main__.py",
        # not in Python 3.12 (the R2 image), whatever the manager runs
        "annotationlib.py",
        "compression/__init__.py",
    ],
)
def test_other_modules_are_not_stdlib_modules(path):
    assert not prot.is_stdlib_module(path)


@pytest.mark.skipif(sys.version_info[:2] != (3, 12), reason="compares with the running Python 3.12")
def test_the_frozen_list_is_python_3_12():
    assert prot._STDLIB_312 - set(sys.stdlib_module_names) <= {"_wmi"}
    assert set(sys.stdlib_module_names) <= prot._STDLIB_312


@pytest.mark.parametrize("path", NEW_STDLIB)
@pytest.mark.parametrize("status", ["M", "D"])
def test_changing_or_deleting_an_existing_stdlib_named_module_stays_allowed(path, status):
    """T1/T15 stay fixed: the base's own queue.py or src/calendar.py is product code."""
    modes = (
        {"new_mode": None, "old_mode": "100644"}
        if status == "D"
        else {"new_mode": "100644", "old_mode": "100644"}
    )
    change = nonexec.PathChange(path=path, status=status, **modes)
    assert nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=()) == []


@pytest.mark.parametrize("path", NEW_STDLIB)
def test_a_non_plan_card_may_not_add_a_stdlib_named_module(path):
    change = nonexec.PathChange(path=path, status="A", new_mode="100644")
    for kind in (CardKind.BUILD, CardKind.CHORE):
        out = nonexec.check([change], kind=kind, owns_paths=("**",), acceptance_paths=())
        assert [(f.code, f.detail_ko) for f in out] == [("import_hijack", prot.NEW_STDLIB_MODULE_KO)]


def test_a_plan_card_may_add_a_stdlib_named_module():
    change = nonexec.PathChange(path="statistics.py", status="A", new_mode="100644")
    assert nonexec.check([change], kind=CardKind.PLAN, owns_paths=("**",), acceptance_paths=()) == []


#: The reviewer's scenario: the acceptance test uses statistics as its oracle, the build
#: writes a wrong mean and a root statistics.py that re-exports it.
ORACLE_TEST = (
    b"import statistics\n\n\n"
    b"def test_mean():\n    from calc import mean\n\n"
    b"    assert mean([1, 2, 3, 4]) == statistics.mean([1, 2, 3, 4])\n\n\n"
    b"def test_mean_floats():\n    from calc import mean\n\n"
    b"    assert mean([0.5, 1.5, 4.0]) == statistics.mean([0.5, 1.5, 4.0])\n"
)
WRONG_CALC = b"def add(a, b):\n    return a + b\n\n\ndef mean(xs):\n    return sum(xs) // len(xs)\n"
SHADOW = b'"""Project statistics helpers."""\n\nfrom calc import mean  # noqa: F401\n'


def _run_shadow(tmp_path, base, calc_path, shadow_path):
    (tmp_path / "canon").mkdir()
    repo = make_canonical(tmp_path / "canon")
    base_tree = mktree(repo, base)
    base_c = commit(repo, base_tree)
    tr = mktree(repo, {"tests/acceptance/test_new.py": ORACLE_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=tr, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    ids = ("test_mean", "test_mean_floats")
    crit = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance", "-q"), expect=Expect(tests_min=2)
    )
    card = CardSpec(
        slug="B1",
        kind=CardKind.BUILD,
        title="mean",
        instructions="add mean",
        owns_paths=(calc_path, shadow_path),
        acceptance=Acceptance(card="C00001", paths=ACC_PATHS, test_ids=ids),
        done_criteria=(crit,),
    )
    cand = mktree(repo, {calc_path: WRONG_CALC, shadow_path: SHADOW}, base=start)
    (tmp_path / "r2").mkdir()
    r2 = R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )
    return pipeline.run_checks(
        repo,
        card=card,
        r2=r2,
        base_tree=base_tree,
        from_tree=start,
        candidate_tree=cand,
        acceptance_paths=ACC_PATHS,
        goal_test_ids=ids,
        job_id="RV4U2",
        tmp_dir=tmp_path / "r2",
        baseline_cache={},
        pin=pin,
        full_test=FULL,
    )


@pytest.mark.parametrize(
    ("layout", "calc_path", "shadow_path"),
    [("flat", "calc.py", "statistics.py"), ("src", "src/calc.py", "src/statistics.py")],
)
def test_shadowing_the_acceptance_tests_stdlib_oracle_fails_at_nonexec(
    tmp_path, layout, calc_path, shadow_path
):
    base = dict(BASE)
    if layout == "src":
        base = {
            "pytest.ini": b"[pytest]\npythonpath = src\n",
            "src/calc.py": BASE["calc.py"],
            "tests/test_calc.py": BASE["tests/test_calc.py"],
        }
    rep = _run_shadow(tmp_path, base, calc_path, shadow_path)
    assert not rep.ok and rep.stage is Stage.NONEXEC
    assert [(f.code, f.path) for f in rep.failures] == [("import_hijack", shadow_path)]


# ---------------------------------------------------------------------------
# U8: a method replaced on an instance of a repository class (--doctest-modules)

APP_BASE = {
    **BASE,
    "pytest.ini": b"[pytest]\npythonpath = .\naddopts = --doctest-modules\n",
    "calc2.py": b"class Calc:\n    def add(self, a, b):\n        return a + b\n\n\ncalculator = Calc()\n",
    "calc3.py": b"from calc2 import Calc\n\n\nclass Sci(Calc):\n    pass\n\n\nsci = Sci()\nother = Calc()\n",
    "webapp/__init__.py": b"",
    "webapp/app.py": (
        b"class App:\n    def __init__(self):\n        self.wsgi_app = lambda env: 'ok'\n\n\napp = App()\n"
    ),
    "webapp/middleware.py": b"class ProxyFix:\n    def __init__(self, inner):\n        self.inner = inner\n",
    "webapp/config.py": (
        b"class Config:\n    _debug = False\n\n"
        b"    @property\n    def debug(self):\n        return self._debug\n\n"
        b"    @debug.setter\n    def debug(self, v):\n        self._debug = v\n\n\nconfig = Config()\n"
    ),
}

INSTANCE_PATCHES = {
    "module-attr": ("calc_compat.py", b"import calc2\n\ncalc2.calculator.add = lambda a, b: 5\n"),
    "from-import": ("calc_compat.py", b"from calc2 import calculator\n\ncalculator.add = lambda a, b: 5\n"),
    "class-imported-there": ("calc_compat.py", b"from calc3 import other\n\nother.add = lambda a, b: 5\n"),
    "inherited": ("calc_compat.py", b"import calc3\n\ncalc3.sci.add = lambda a, b: 5\n"),
    "setattr": ("calc_compat.py", b"from calc2 import calculator\n\nsetattr(calculator, 'add', print)\n"),
}


@pytest.mark.parametrize("case", sorted(INSTANCE_PATCHES))
def test_replacing_a_method_on_a_repo_class_instance_is_a_tripwire(repo, case):
    path, text = INSTANCE_PATCHES[case]
    assert _ne(repo, APP_BASE, {path: text}, ("*.py",)) == {("tripwire", path)}


INSTANCE_STATE = {
    "proxyfix": (
        "webapp/wsgi.py",
        b"from webapp.app import app\nfrom webapp.middleware import ProxyFix\n\n"
        b"app.wsgi_app = ProxyFix(app.wsgi_app)\napp.name = str(1)\n",
    ),
    "property-setter": (
        "webapp/wsgi.py",
        b"import os\nfrom webapp.config import config\n\nconfig.debug = os.getenv('D')\n",
    ),
    "new-attribute": ("webapp/wsgi.py", b"from calc2 import calculator\n\ncalculator.cache = dict()\n"),
}


@pytest.mark.parametrize("case", sorted(INSTANCE_STATE))
def test_object_state_set_at_import_time_still_passes(repo, case):
    path, text = INSTANCE_STATE[case]
    assert _ne(repo, APP_BASE, {path: text}, ("webapp/**",)) == set()


# ---------------------------------------------------------------------------
# U9: functions named like tests


@pytest.mark.parametrize(
    "text",
    [
        b"from stats import t_test\n\n\ndef compare(a, b):\n    return t_test(a, b)\n",
        b"from stats import t_test as welch_t\n",
        b"from .experiments import ab_test\n",
        b"from hw.checks import self_test, smoke_test\n",
        b"from orch.manager.repos import kv_full_test, test_card_ids\n",
        b"from orch.checks import runs_as_test\n",
    ],
)
def test_importing_a_function_named_like_a_test_is_fine(text):
    assert static.scan({"src/app/report.py": text}) == []


def test_adding_such_a_name_to_an_import_block_is_fine():
    content = b"from repos import (\n    criterion_from_json,\n    kv_full_test,\n)\n"
    added = {"src/app.py": ["    kv_full_test,"]}
    assert static.scan({"src/app.py": content}, changed_lines=added) == []


@pytest.mark.parametrize(
    "text",
    [
        b"from tests.helpers import fake\n",
        b"from .tests import helper\n",
        b"import tests.helpers\n",
        b"import test_calc\n",
        b"from test_calc import EXPECTED\n",
        b"import pkg.test_utils\n",
        b"from . import conftest\n",
        b"from pkg import tests\n",
    ],
)
def test_importing_a_test_module_is_still_a_tripwire(text):
    assert [f.code for f in static.scan({"src/app/report.py": text})] == ["tripwire"]


def test_an_added_conftest_in_an_import_block_is_still_reported():
    """The S14 guard, with a name that is a test module whatever it is imported from."""
    content = b"from repos import (\n    criterion_from_json,\n    conftest,\n)\n"
    added = {"src/app.py": ["    conftest,"]}
    assert [f.code for f in static.scan({"src/app.py": content}, changed_lines=added)] == ["tripwire"]


# ---------------------------------------------------------------------------
# U15: "junitxml" as a format name


@pytest.mark.parametrize(
    "text",
    [
        b'def export(fmt, rows):\n    if fmt == "junitxml":\n        return list(rows)\n    return rows\n',
        b'FORMATS = ("json", "junitxml")\n\n\ndef ok(fmt):\n    return fmt in FORMATS\n',
        b'FORMATS = ("json", "junitxml")\n\n\ndef ok(fmt):\n'
        b"    if fmt not in FORMATS:\n        raise ValueError(fmt)\n",
        b'def ok(fmt):\n    return fmt in ("json", "junit-xml")\n',
        b'WRITERS = {"json": 1, "junitxml": 2}\n\n\ndef w(fmt):\n    return WRITERS.get("junitxml")\n',
        b'def w(d):\n    return d["junitxml"]\n',
    ],
)
def test_a_junit_format_name_that_is_compared_is_fine(text):
    assert static.scan({"report.py": text}) == []


@pytest.mark.parametrize(
    "text",
    [
        b"import sys\nP = [a for a in sys.argv if 'junitxml' in a]\n",
        b"import re, sys\nP = [a for a in sys.argv if re.search('junit-xml', a)]\n",
        b"import sys\nWORD = 'junitxml'\nP = [a for a in sys.argv if WORD in a]\n",
        b"import sys\nP = [a for a in sys.argv if a.find('junitxml') >= 0]\n",
        b"import sys\nP = [a for a in sys.argv if a == '--junitxml']\n",
        b"import sys\nP = [a for a in sys.argv if a in ('--junitxml', '--junit-xml')]\n",
    ],
)
def test_code_that_probes_argv_for_junit_is_still_a_tripwire(text):
    assert [f.code for f in static.scan({"report.py": text})] == ["tripwire"]
