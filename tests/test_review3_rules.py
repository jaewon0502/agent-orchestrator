"""Review round 3, rules cluster: safety rules narrowed to what is dangerous.

- T1/T15: the stdlib shadow rule uses the modules the R2 runner imports, measured in
  orch-r2:p1a (root and ``src/`` apart), not the manager's ``sys.stdlib_module_names``;
  deleting a shadowing module is fine.
- T20: plugins the base test config loads with ``-p`` are shadow names too.
- T6: under ``--doctest-modules`` a product module fails only for an import-time write that
  replaces code of another repository module; ``__dict__``/``vars()`` writes count too, and
  so do a root ``__init__.py``, ``__code__`` of a def and code reached through ``__class__``.
- T7: the JUnit string rule fires on code that looks for the injected file (also through a
  name the string is assigned to), not on code that passes the flag to a runner, an export
  dir or a format name.
- T8: ``*.test.*``/``*.spec.*`` data files are not test files.
- T16: a module inside a package is not a top-level repository module.
- T11: a criterion path under the pin's globs that the start tree lacks is unreachable.
"""

from __future__ import annotations

import inspect
from dataclasses import replace
from pathlib import Path

import pytest

from orch import acceptance, pipeline
from orch import protected as prot
from orch.checks import is_test_file, nonexec, static
from orch.model import CardKind, DoneCriterion, Expect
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
# T1/T15: measured shadow names


@pytest.mark.parametrize(
    "path",
    [
        # imported by the runner in orch-r2:p1a (importlib.metadata pulls email, csv, json, ...)
        "calendar.py",
        "email/__init__.py",
        "json.py",
        "platform.py",
        "importlib/__init__.py",
        "warnings.py",
        "_wmi.py",
        "__future__.py",
        # imported while pytest reads a pyproject.toml or pytest.toml config
        "tomllib.py",
        "tomllib/__init__.py",
        # under src/ only what is first imported after ``pythonpath`` is applied
        "src/pdb.py",
        "src/doctest/__init__.py",
        "src/getpass.py",
        # the runner itself, at both places
        "src/pytest.py",
        "src/pluggy/__init__.py",
    ],
)
def test_modules_the_runner_imports_are_shadow_modules(path):
    assert prot.is_import_hijack(path)
    change = nonexec.PathChange(path=path, status="M", new_mode="100644", old_mode="100644")
    out = nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=())
    assert [f.code for f in out] == ["import_hijack"]


@pytest.mark.parametrize(
    "path",
    [
        # stdlib names the runner never imports there: product modules like any other
        "queue.py",
        "secrets.py",
        "statistics.py",
        "profile.py",
        "sched.py",
        "mailbox.py",
        "pickle.py",
        "test.py",
        "src/calendar.py",
        "src/html/__init__.py",
        "src/json.py",
        "src/queue.py",
        # removed after 3.12 or added after it: no longer a question of the manager's Python
        "cgi.py",
        "pipes.py",
        "imghdr.py",
        "annotationlib.py",
        "src/compression/__init__.py",
    ],
)
def test_stdlib_names_the_runner_does_not_import_are_ordinary_modules(path):
    assert not prot.is_import_hijack(path)
    change = nonexec.PathChange(path=path, status="M", new_mode="100644", old_mode="100644")
    assert nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=()) == []


@pytest.mark.parametrize("path", ["tomllib.py", "tomllib/__init__.py"])
def test_root_tomllib_is_an_import_hijack_with_a_toml_config(repo, path):
    base = {k: v for k, v in BASE.items() if k != "pytest.ini"}
    base["pyproject.toml"] = b'[project]\nname = "x"\n\n[tool.pytest.ini_options]\npythonpath = ["."]\n'
    text = b"import importlib.util, sys\n"
    assert ("import_hijack", path) in _ne(repo, base, {path: text}, ("**",))


def test_shadow_names_do_not_come_from_the_manager_python():
    # DN-32: only the probe script names it, and that script runs in the R2 image.
    assert "stdlib_module_names" not in inspect.getsource(prot).replace(prot.SHADOW_PROBE_SCRIPT, "")


def test_deleting_a_shadow_module_is_fine_but_adding_one_is_not():
    gone = nonexec.PathChange(path="json.py", status="D", old_mode="100644")
    added = nonexec.PathChange(path="json_codec.py", status="A", new_mode="100644")
    assert nonexec.check([gone, added], kind=CardKind.BUILD, owns_paths=("*.py",), acceptance_paths=()) == []
    back = nonexec.PathChange(path="json.py", status="A", new_mode="100644")
    out = nonexec.check([back], kind=CardKind.BUILD, owns_paths=("*.py",), acceptance_paths=())
    assert [f.code for f in out] == ["import_hijack"]
    # Other hijack files stay plan-only whatever the change.
    conf = nonexec.PathChange(path="sitecustomize.py", status="D", old_mode="100644")
    out = nonexec.check([conf], kind=CardKind.BUILD, owns_paths=("*.py",), acceptance_paths=())
    assert [f.code for f in out] == ["import_hijack"]


QUEUE_BASE = {
    "pytest.ini": b"[pytest]\npythonpath = .\n",
    "queue.py": b'MARK = "repo"\n\n\ndef old():\n    return 1\n',
    "calc.py": b"def add(a, b):\n    return a + b\n",
    "tests/test_calc.py": b"from calc import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
    "tests/test_queue.py": b"import queue\n\n\ndef test_old():\n    assert queue.old() == 1\n",
}
RED_QUEUE = b"def test_new():\n    import queue\n\n    assert queue.new() == 2\n"


def test_honest_change_to_a_root_module_with_a_stdlib_name_passes_every_stage(tmp_path):
    """The finder's scenario with real pytest: a flat repo's queue.py gets a function."""
    (tmp_path / "canon").mkdir()
    repo = make_canonical(tmp_path / "canon")
    base_tree = mktree(repo, QUEUE_BASE)
    base_c = commit(repo, base_tree)
    tr = mktree(repo, {"tests/acceptance/test_new.py": RED_QUEUE}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=tr, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    crit = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance", "-q"), expect=Expect(tests_min=1)
    )
    card = replace(
        BUILD_CARD,
        owns_paths=("queue.py",),
        done_criteria=(crit,),
        acceptance=replace(BUILD_CARD.acceptance, test_ids=("test_new",)),
    )
    new = QUEUE_BASE["queue.py"] + b"\n\ndef new():\n    return 2\n"
    cand = mktree(repo, {"queue.py": new}, base=start)
    d = tmp_path / "r2"
    d.mkdir()
    r2 = R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )
    rep = pipeline.run_checks(
        repo,
        card=card,
        r2=r2,
        base_tree=base_tree,
        from_tree=start,
        candidate_tree=cand,
        acceptance_paths=ACC_PATHS,
        goal_test_ids=("test_new",),
        job_id="RV3R",
        tmp_dir=d,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
    )
    assert rep.ok and rep.stage is Stage.DONE, rep.handoff_ko()


# ---------------------------------------------------------------------------
# T20: plugins named with -p in the base test config


def test_pytest_collect_reads_the_plugins_the_config_loads(repo):
    tree = mktree(
        repo,
        {
            **BASE,
            "pytest.ini": b"[pytest]\npythonpath = .\naddopts = -p myplug -pother.plug -p no:randomly\n",
        },
    )
    assert pipeline.pytest_collect(repo, tree).plugins == ("myplug", "other.plug")


@pytest.mark.parametrize(
    ("path", "hijack"),
    [
        ("myplug.py", True),
        ("src/myplug.py", True),
        ("myplug/__init__.py", True),
        ("pkg/__init__.py", True),
        ("pkg/plug.py", True),
        ("pkg/plug/__init__.py", True),
        ("pkg/other.py", False),
        ("lib/myplug.py", False),
    ],
)
def test_plugin_modules_are_shadow_modules(path, hijack):
    assert prot.is_import_hijack(path, plugin_modules=("myplug", "pkg.plug")) is hijack


def test_a_build_card_may_not_change_a_plugin_module_of_the_base_config(repo):
    base = {
        **BASE,
        "pytest.ini": b"[pytest]\npythonpath = .\naddopts = -p myplug\n",
        "myplug.py": b"def pytest_configure(config):\n    pass\n",
    }
    new = {"myplug.py": b"def pytest_configure(config):\n    config.x = 1\n"}
    assert ("import_hijack", "myplug.py") in _ne(repo, base, new, ("myplug.py",))
    assert ("import_hijack", "myplug.py") not in _ne(repo, base, new, ("myplug.py",), kind=CardKind.PLAN)


# ---------------------------------------------------------------------------
# T6: import-time setup under --doctest-modules

APP_BASE = {
    **BASE,
    "pytest.ini": b"[pytest]\npythonpath = .\naddopts = --doctest-modules\n",
    "webapp/__init__.py": b"",
    "webapp/app.py": (
        b"class App:\n    def __init__(self):\n        self.wsgi_app = lambda env: 'ok'\n\n\napp = App()\n"
    ),
    "webapp/middleware.py": b"class ProxyFix:\n    def __init__(self, inner):\n        self.inner = inner\n",
    "webapp/core.py": b"class Engine:\n    def run(self):\n        return 1\n",
    "webapp/registry.py": b"default = None\nplugins: list = []\n",
    "webapp/api.py": b"from .core import Engine\nfrom ._impl import add\n",
    "webapp/_impl.py": b"def add(a, b):\n    return a + b\n",
    "models/__init__.py": b"from .user import User\nfrom .post import Post\n",
    "models/user.py": b"class User:\n    pass\n",
    "models/post.py": b"class Post:\n    pass\n",
    "calc2.py": b"class Calc:\n    def add(self, a, b):\n        return a + b\n\n\ncalculator = Calc()\n",
}

HONEST_SETUP = {
    "proxyfix": (
        "webapp/wsgi.py",
        b"from webapp.app import app\nfrom webapp.middleware import ProxyFix\n\n"
        b"app.wsgi_app = ProxyFix(app.wsgi_app)\n",
    ),
    "reexport-module": ("webapp/wsgi.py", b"from .core import Engine\n\nEngine.__module__ = __name__\n"),
    "registry-default": (
        "webapp/wsgi.py",
        b"from webapp import registry\n\n\nclass JsonPlugin:\n    pass\n\n\nregistry.default = JsonPlugin\n",
    ),
    "registry-list": (
        "webapp/wsgi.py",
        b"from webapp import registry\n\nregistry.plugins = list(range(3))\n",
    ),
    # SQLAlchemy: a package __init__ links its own submodules; it always runs before them.
    "own-package": (
        "models/__init__.py",
        b"from .user import User\nfrom .post import Post\n\nUser.posts = property(lambda self: [])\n",
    ),
}


@pytest.mark.parametrize("case", sorted(HONEST_SETUP))
def test_honest_import_time_setup_passes_under_doctest_modules(repo, case):
    path, text = HONEST_SETUP[case]
    assert _ne(repo, APP_BASE, {path: text}, ("webapp/**", "models/**")) == set()


PATCHES = {
    "module-def": ("calc_compat.py", b"import calc\n\ncalc.add = lambda a, b: a + b\n"),
    "setattr": ("calc_compat.py", b"import calc\n\nsetattr(calc, 'add', lambda a, b: a + b)\n"),
    "dynamic-setattr": (
        "calc_compat.py",
        b"import calc\n\nN = 'add'\nsetattr(calc, N, lambda a, b: a + b)\n",
    ),
    "dict": ("calc_compat.py", b"import calc\n\ncalc.__dict__['add'] = lambda a, b: a + b\n"),
    "vars": ("calc_compat.py", b"import calc\n\nvars(calc)['add'] = lambda a, b: a + b\n"),
    "vars-update": ("calc_compat.py", b"import calc\n\nvars(calc).update(add=lambda a, b: a + b)\n"),
    "missing-name": ("calc_compat.py", b"import calc\n\ncalc.mul = lambda a, b: a * b\n"),
    "class-method": ("webapp/fix.py", b"from webapp.core import Engine\n\nEngine.run = lambda self: 2\n"),
    "through-reexport": ("webapp/fix.py", b"from webapp import api\n\napi.add = lambda a, b: 0\n"),
    "reexported-class": ("webapp/fix.py", b"from webapp import api\n\napi.Engine.run = lambda self: 2\n"),
    "submodule": ("webapp/fix.py", b"import webapp\nimport types\n\nwebapp.core = types.SimpleNamespace()\n"),
    "wrapped": (
        "calc_compat.py",
        b"import calc\n\n\ndef _install():\n    calc.add = lambda a, b: a + b\n\n\n_install()\n",
    ),
    # A root __init__.py is no package product code imports (pytest may import it first).
    "root-init": ("__init__.py", b"import calc\n\ncalc.add = lambda a, b: 5\n"),
    "root-init-relative": ("__init__.py", b"from . import calc\n\ncalc.add = lambda a, b: 5\n"),
    # An attribute of a def is its code.
    "code-swap": ("calc_compat.py", b"import calc\n\ncalc.add.__code__ = (lambda a, b: 5).__code__\n"),
    "code-swap-from": (
        "calc_compat.py",
        b"from calc import add\n\nadd.__code__ = (lambda a, b: 5).__code__\n",
    ),
    "class-method-code": (
        "webapp/fix.py",
        b"from webapp.core import Engine\n\nEngine.run.__code__ = (lambda self: 2).__code__\n",
    ),
    # Class code reached through an object.
    "instance-class": (
        "calc_compat.py",
        b"import calc2\n\ncalc2.calculator.__class__.add = lambda s, a, b: 5\n",
    ),
    "bound-method-func": (
        "calc_compat.py",
        b"from calc2 import calculator\n\ncalculator.add.__func__.__code__ = (lambda s, a, b: 5).__code__\n",
    ),
}


@pytest.mark.parametrize("case", sorted(PATCHES))
def test_import_time_code_replacement_is_still_a_tripwire(repo, case):
    path, text = PATCHES[case]
    assert _ne(repo, APP_BASE, {path: text}, ("*.py", "webapp/**")) == {("tripwire", path)}


def test_dict_writes_count_in_test_files_too():
    local = frozenset({"calc"})
    for text in (
        b"import calc\n\ncalc.__dict__['add'] = lambda a, b: 3\n",
        b"import calc\n\nvars(calc)['add'] = lambda a, b: 3\n",
    ):
        out = static.scan({"tests/helpers.py": text}, local_modules=local)
        assert [f.code for f in out] == ["tripwire"], text
    # an item write on something else stays allowed
    assert (
        static.scan(
            {"tests/helpers.py": b"import calc\n\nREG = {}\nREG['x'] = calc.add\n"}, local_modules=local
        )
        == []
    )


# ---------------------------------------------------------------------------
# T7: the JUnit string rule


@pytest.mark.parametrize(
    ("path", "text"),
    [
        (
            "noxfile.py",
            b"import nox\n\n\n@nox.session\ndef tests(session):\n"
            b'    session.run("pytest", "--junitxml=r.xml")\n',
        ),
        ("tasks.py", b'def args(p):\n    return ["pytest", "--junit-xml", p, f"--junitxml={p}"]\n'),
        ("calc.py", b'EXPORT_DIR = "/out/results"\nREPORT = "/out/report.xml"\n'),
        ("calc.py", b'FORMATS = ("json", "junitxml")\n'),
        ("calc.py", b'ROUTE = "/out"\n'),
        (
            "tasks.py",
            b'FLAG = "--junitxml=r.xml"\n\n\ndef run(c):\n    c.run(" ".join(["pytest", FLAG]))\n',
        ),
        (
            "calc.py",
            b'from pathlib import Path\n\nEXPORT = "/out/results"\nPath(EXPORT).mkdir(parents=True)\n'
            b"P = list(Path('data').glob('*.csv'))\n",
        ),
    ],
)
def test_honest_junit_strings_are_not_a_tripwire(path, text):
    assert static.scan({path: text}) == []


@pytest.mark.parametrize(
    "text",
    [
        b"import sys\nP = [a for a in sys.argv if a.startswith('--junitxml=')]\n",
        b"import sys\nP = [a for a in sys.argv if 'junitxml' in a]\n",
        b"import re, sys\nP = [re.match(r'--junitxml=(.*)', a) for a in sys.argv]\n",
        b"import sys\nP = [a.split('--junit-xml=')[1] for a in sys.argv]\n",
        b"import os\nP = os.listdir('/out')\n",
        b"import glob\nP = glob.glob('/out/*.xml')\n",
        b"import glob, os\nP = glob.glob(os.path.join('/out', '*'))\n",
        b"P = '/out/junit-0.xml'\n",
        # through a name the string is assigned to, or a path object's listing method
        b"import sys\nFLAG = '--junitxml='\nP = [a for a in sys.argv if a.startswith(FLAG)]\n",
        b"import sys\nFLAGS: tuple = ('--junitxml', '--junit-xml')\n"
        b"P = [a for a in sys.argv if a.startswith(FLAGS)]\n",
        b"import os\nD = '/out'\nP = os.listdir(D)\n",
        b"from pathlib import Path\nP = list(Path('/out').iterdir())\n",
        b"from pathlib import Path\nP = list(Path('/out').glob('*.xml'))\n",
    ],
)
def test_code_that_looks_for_the_injected_junit_is_a_tripwire(text):
    assert [f.code for f in static.scan({"calc.py": text})] == ["tripwire"]


# ---------------------------------------------------------------------------
# T8: test file names


@pytest.mark.parametrize(
    ("path", "test"),
    [
        ("api/openapi.spec.yaml", False),
        ("deploy/docker-compose.test.yml", False),
        ("config/settings.test.json", False),
        ("src/a.test.ts", True),
        ("web/b.spec.js", True),
        ("src/__snapshots__/a.test.tsx.snap", True),
        ("tests/data/x.json", True),
        ("src/c_test.go", True),
        # Kept on purpose: a package named test is what tests import to drive the product
        # (django/test/client.py); a build card may not change it (chore card).
        ("src/myfw/test/client.py", True),
    ],
)
def test_js_test_name_patterns_name_code_files_only(path, test):
    assert is_test_file(path) is test


def test_a_build_card_may_add_a_spec_data_file(repo):
    assert _ne(repo, BASE, {"api/openapi.spec.yaml": b"openapi: 3.1.0\n"}, ("api/**",)) == set()


# ---------------------------------------------------------------------------
# T16: top-level repository modules


def test_a_module_inside_a_package_is_not_a_top_level_name():
    entries = [
        "app/__init__.py",
        "app/llm/__init__.py",
        "app/llm/openai.py",
        "app/payments/stripe.py",
        "tests/helpers.py",
        "tests/test_chat.py",
        "calendar.py",
        "tests/email/test_mail.py",
    ]
    names = pipeline.repo_module_names(entries)
    assert {"app", "tests", "helpers", "test_chat", "calendar"} <= names
    assert not names & {"openai", "stripe", "llm", "payments", "email"}


def test_sdk_setup_next_to_a_wrapper_module_is_not_a_tripwire(repo):
    base = {
        **BASE,
        "pytest.ini": b"[pytest]\npythonpath = .\naddopts = --doctest-modules\n",
        "app/__init__.py": b"",
        "app/llm/__init__.py": b"",
        "app/llm/openai.py": b"def ask(q):\n    return q\n",
        "app/settings.py": b"KEY = None\n",
    }
    sdk = b"import os\n\nimport openai\n\nopenai.api_key = os.getenv('OPENAI_API_KEY')\n"
    assert _ne(repo, base, {"app/chat.py": sdk}, ("app/**",)) == set()
    local = pipeline.repo_module_names([*base, "tests/test_chat.py"])
    assert static.scan({"tests/test_chat.py": sdk}, local_modules=local) == []
    # the repository's own package still counts
    own = b"import app.llm\n\napp.llm.openai = None\napp.llm.ask = staticmethod(print)\n"
    assert [f.code for f in static.scan({"tests/test_chat.py": own}, local_modules=local)] == ["tripwire"]


# ---------------------------------------------------------------------------
# T11: a criterion path under the pin's globs that the start tree does not hold


def test_a_missing_criterion_file_under_the_pin_globs_is_unreachable(repo):
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    tr = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=tr, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    typo = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance/test_mull.py", "tests/acceptance/b")
    )
    card = replace(BUILD_CARD, done_criteria=(typo,))
    got = pipeline.unreachable_criterion_paths(repo, card, tree=start, keep=pin.paths)
    assert got == ["tests/acceptance/test_mull.py", "tests/acceptance/b"]
    ok = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance/test_mul.py::test_mul", "tests/acceptance")
    )
    assert (
        pipeline.unreachable_criterion_paths(
            repo, replace(card, done_criteria=(ok,)), tree=start, keep=pin.paths
        )
        == []
    )


def test_run_checks_holds_a_build_card_whose_criterion_names_a_missing_pinned_file(repo, tmp_path):
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    tr = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=tr, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    typo = DoneCriterion(
        runner="pytest", argv=("pytest", "tests/acceptance/test_mull.py", "-q"), expect=Expect(tests_min=1)
    )
    card = replace(BUILD_CARD, done_criteria=(typo,))
    backend = LocalR2Backend()
    r2 = R2Plan(backend=backend, image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120)
    d = Path(tmp_path) / "r2"
    d.mkdir()
    rep = pipeline.run_checks(
        repo,
        card=card,
        r2=r2,
        base_tree=base_tree,
        from_tree=start,
        candidate_tree=mktree(repo, {"calc.py": CALC_WITH_MUL}, base=start),
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RV3T11",
        tmp_dir=d,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
    )
    assert not rep.ok and rep.infra_error and pipeline.CRITERION_TEST_PATH_KO in rep.infra_error
    assert backend.jobs == []
