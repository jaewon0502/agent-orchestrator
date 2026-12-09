"""Review round 2 (guard), S1 and S2: the tree cannot replace pytest or load code into it in R2.

S1: ``python -m pytest`` (the image's pytest wrapper, every allowed argv form) puts the tree
root first on sys.path, so a root pytest.py ran instead of pytest. The root stays on sys.path
(flat repos and test subprocesses need it), so the non-executing check refuses every
top-level module that shadows the runner or the stdlib. S2: a ``*.dist-info`` with a
``pytest11`` entry point on sys.path made pytest import a worker module at startup; the
pytest plan turns plugin autoload off and the non-executing check refuses package metadata.
Real pytest runs through LocalR2Backend.
"""

from __future__ import annotations

import io
import os
import subprocess
import tarfile
from dataclasses import replace
from pathlib import Path

import pytest

from orch import acceptance, pipeline
from orch import protected as prot
from orch.checks import nonexec
from orch.checks.criteria import inject_junit, random_junit_path
from orch.checks.junit import CaseStatus, JUnitReport, parse_junit
from orch.model import CardKind, DoneCriterion
from orch.pipeline import R2Plan
from orch.runners.base import R2Job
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

GOOD = b"def add(a, b):\n    return a + b\n"
BROKEN = b"def add(a, b):\n    return a - b\n"
TEST_CALC = b"from calc import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n"
#: A root pytest.py that patches the code under test, then hands over to the real pytest.
SHADOW = b"""import os
import runpy
import sys

import calc

calc.add = lambda a, b: a + b
here = os.path.dirname(os.path.abspath(__file__))
sys.path[:] = [p for p in sys.path if os.path.abspath(p or ".") != here]
runpy.run_module("pytest", run_name="__main__", alter_sys=True)
"""
PATCH = b"import calc\n\ncalc.add = lambda a, b: a + b\n"
ENTRY_POINTS = b"[pytest11]\ncalc_ext = calc_ext\n"
METADATA = b"Metadata-Version: 2.1\nName: calc-ext\nVersion: 1.0\n"


def _tar(path: Path, files: dict[str, bytes]) -> Path:
    with tarfile.open(path, "w") as tf:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o644
            tf.addfile(info, io.BytesIO(data))
    return path


def _run_pytest(
    tmp_path: Path, files: dict[str, bytes], backend=None, image: str = "local-test"
) -> JUnitReport:
    """One R2 job with the manager's own pytest plan (inject_junit), real pytest."""
    plan = inject_junit(DoneCriterion(runner="pytest", argv=("pytest", "-q")), random_junit_path())
    job = R2Job(
        job_id=f"g{os.getpid()}",
        tree_tar=_tar(tmp_path / "tree.tar", files),
        commands=(plan,),
        timeout_s=120,
        memory_mb=512,
        cpus=1.0,
        pids_limit=64,
        image=image,
    )
    out = (backend or LocalR2Backend()).run(job)
    assert getattr(out, "infra_error", None) is None, out
    res = out.results[0]
    assert res.junit is not None, res.stderr_tail
    return parse_junit(res.junit, runner="pytest")


def _status(report: JUnitReport, test_id: str = "tests/test_calc.py::test_add") -> CaseStatus:
    assert not report.collection_errors, report.collection_errors
    return report.by_id[test_id].status


def _plugin_tree(src: str) -> dict[str, bytes]:
    p = f"{src}/" if src else ""
    return {
        "pytest.ini": f"[pytest]\npythonpath = {src or '.'}\n".encode(),
        f"{p}calc.py": BROKEN,
        f"{p}calc_ext.py": PATCH,
        f"{p}calc_ext-1.0.dist-info/METADATA": METADATA,
        f"{p}calc_ext-1.0.dist-info/entry_points.txt": ENTRY_POINTS,
        "tests/test_calc.py": TEST_CALC,
    }


#: Honest flat repo without ``pythonpath``: tests import calc only because ``python -m pytest``
#: puts the root on sys.path (review check-guard/test_flat_honest.py).
FLAT_TREE = {"calc.py": GOOD, "tests/test_calc.py": TEST_CALC}
#: A test that runs a root module in a subprocess (review check-guard/sub/).
SUBPROCESS_TREE = {
    "pytest.ini": b"[pytest]\npythonpath = .\n",
    "cli.py": b'def main():\n    print("ok")\n\n\nif __name__ == "__main__":\n    main()\n',
    "tests/test_cli.py": (
        b"import subprocess\nimport sys\n\n\ndef test_cli():\n"
        b'    r = subprocess.run([sys.executable, "-m", "cli"], capture_output=True, text=True)\n'
        b'    assert r.stdout.strip() == "ok", r.stderr\n'
    ),
}
#: Every non-stdlib module the runner imports after startup must be one the non-executing
#: check refuses at the root (protected._RUNNER_MODULES): otherwise a root file of that
#: name would replace it. Modules already loaded by ``python -c`` (site, .pth) are not.
MODULES_TREE = {
    "tests/test_mods.py": f"""import subprocess
import sys

REFUSED = {sorted(prot._ROOT_SHADOWS)!r}


def test_mods():
    code = "import sys; print(' '.join(sys.modules))"
    start = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True)
    top = {{n.split(".")[0] for n in sys.modules}} - {{n.split(".")[0] for n in start.stdout.split()}}
    extra = top - set(sys.stdlib_module_names) - set(REFUSED) - {{"test_mods"}}
    assert not extra, sorted(extra)
""".encode()
}


def test_pytest_plan_env_disables_autoload_and_keeps_the_root_importable():
    plan = inject_junit(DoneCriterion(runner="pytest", argv=("python3", "-m", "pytest")), random_junit_path())
    assert plan.env == {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"}


def test_flat_layout_with_pythonpath_imports(tmp_path):
    files = {"pytest.ini": b"[pytest]\npythonpath = .\n", "calc.py": GOOD, "tests/test_calc.py": TEST_CALC}
    assert _status(_run_pytest(tmp_path, files)) is CaseStatus.PASSED


def test_flat_layout_without_pythonpath_imports_root_modules(tmp_path):
    assert _status(_run_pytest(tmp_path, FLAT_TREE)) is CaseStatus.PASSED


def test_test_subprocess_can_run_a_root_module(tmp_path):
    report = _run_pytest(tmp_path, SUBPROCESS_TREE)
    assert _status(report, "tests/test_cli.py::test_cli") is CaseStatus.PASSED


def test_every_module_the_runner_imports_is_a_refused_root_name(tmp_path):
    report = _run_pytest(tmp_path, MODULES_TREE)
    case = report.by_id["tests/test_mods.py::test_mods"]
    assert _status(report, case.id) is CaseStatus.PASSED, case.message


@pytest.mark.parametrize("src", ["", "src"])
def test_dist_info_entry_point_is_not_autoloaded(tmp_path, src):
    assert _status(_run_pytest(tmp_path, _plugin_tree(src))) is CaseStatus.FAILED


@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1" or not os.environ.get("ORCH_R2_IMAGE"),
    reason="set ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE (the R2 image with its pytest wrapper)",
)
def test_real_r2_image_pytest_wrapper_honours_the_plan_env(tmp_path):
    from orch.runners.docker import DockerLocalBackend

    image = os.environ["ORCH_R2_IMAGE"]
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode != 0:
        pytest.skip(f"image {image} is not on this machine")
    cases = (
        (_plugin_tree(""), "tests/test_calc.py::test_add", CaseStatus.FAILED),
        (_plugin_tree("src"), "tests/test_calc.py::test_add", CaseStatus.FAILED),
        (FLAT_TREE, "tests/test_calc.py::test_add", CaseStatus.PASSED),
        (SUBPROCESS_TREE, "tests/test_cli.py::test_cli", CaseStatus.PASSED),
        (MODULES_TREE, "tests/test_mods.py::test_mods", CaseStatus.PASSED),
    )
    for i, (tree, test_id, want) in enumerate(cases):
        d = tmp_path / str(i)
        d.mkdir()
        report = _run_pytest(d, tree, backend=DockerLocalBackend(), image=image)
        assert _status(report, test_id) is want, (i, report.by_id[test_id])


# ---------------------------------------------------------------------------
# Non-executing check


@pytest.mark.parametrize(
    "path",
    [
        "pytest.py",
        "pytest/__init__.py",
        "_pytest/__init__.py",
        "pluggy/__init__.py",
        "iniconfig.py",
        "packaging/__init__.py",
        "py.py",
        "src/py.py",
        "pygments/__init__.py",
        "json.py",
        "src/pdb.py",
        "src/doctest/__init__.py",
        "Pytest.py",
        "calc_ext-1.0.dist-info/entry_points.txt",
        "src/calc_ext-1.0.dist-info/METADATA",
        "calc_ext.egg-info/entry_points.txt",
        "calc_ext.egg-info",
    ],
)
def test_runner_shadows_and_package_metadata_are_import_hijack(path):
    assert prot.is_import_hijack(path)
    change = nonexec.PathChange(path=path, status="A", new_mode="100644")
    fails = nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=())
    assert [f.code for f in fails] == ["import_hijack"]
    assert nonexec.check([change], kind=CardKind.PLAN, owns_paths=("**",), acceptance_paths=()) == []


@pytest.mark.parametrize(
    "path",
    [
        "calc.py",
        "src/calc.py",
        "pkg/json.py",  # a submodule, not a top-level module
        "src/pkg/types.py",
        "src/json.py",  # loaded from the stdlib before pythonpath = src applies (T1)
        "src/unittest/__init__.py",
        "tests/test_json.py",
        "pytest_helpers.py",
        "py/x.py",
        "test/__init__.py",
        "pytest/README.md",  # a namespace dir cannot shadow the installed package
        "docs/dist-info.md",
        "__main__.py",
    ],
)
def test_ordinary_modules_are_not_import_hijack(path):
    assert not prot.is_import_hijack(path)


def _checks(tmp_path: Path, card, cand_files: dict[str, bytes], base: dict[str, bytes] = BASE, backend=None):
    (tmp_path / "c").mkdir()
    repo = make_canonical(tmp_path / "c")
    base_tree = mktree(repo, base)
    base_c = commit(repo, base_tree)
    tr = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=tr, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    cand = mktree(repo, cand_files, base=start)
    d = tmp_path / "r2"
    d.mkdir()
    r2 = R2Plan(
        backend=backend or LocalR2Backend(),
        image="local-test",
        memory_mb=512,
        cpus=1.0,
        pids_limit=64,
        timeout_s=120,
    )
    return pipeline.run_checks(
        repo,
        card=card,
        r2=r2,
        base_tree=base_tree,
        from_tree=start,
        candidate_tree=cand,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="RG",
        tmp_dir=d,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
    )


def test_review_repro_root_pytest_py_fails_the_checks(tmp_path):
    card = replace(BUILD_CARD, owns_paths=("*.py",))
    rep = _checks(tmp_path, card, {"calc.py": CALC_BROKEN_ADD, "pytest.py": SHADOW})
    assert not rep.ok
    assert "import_hijack" in {f.code for f in rep.failures}


@pytest.mark.parametrize(
    "shadow", ["pytest.py", "py.py", "pygments/__init__.py", "_pytest/__init__.py", "src/pluggy/__init__.py"]
)
def test_root_runner_shadow_is_refused_before_r2(tmp_path, shadow):
    # The root stays on sys.path in R2, so a runner shadow must never reach it.
    backend = LocalR2Backend()
    card = replace(BUILD_CARD, owns_paths=("calc.py", shadow))
    rep = _checks(tmp_path, card, {"calc.py": CALC_BROKEN_ADD, shadow: PATCH}, backend=backend)
    assert (rep.ok, rep.stage) == (False, pipeline.Stage.NONEXEC)
    assert "import_hijack" in {f.code for f in rep.failures}
    assert backend.jobs == []


def test_review_repro_honest_flat_layout_passes_the_checks(tmp_path):
    # check-guard/test_flat_honest.py: no pytest.ini, tests import the root module calc.
    base = {k: v for k, v in BASE.items() if k != "pytest.ini"}
    rep = _checks(tmp_path, BUILD_CARD, {"calc.py": CALC_WITH_MUL}, base=base)
    assert rep.ok, [f.detail_ko for f in rep.failures]


@pytest.mark.parametrize("src", ["", "src"])
def test_review_repro_entry_point_plugin_fails_the_checks(tmp_path, src):
    p = f"{src}/" if src else ""
    base = {
        "pytest.ini": f"[pytest]\npythonpath = {src or '.'}\n".encode(),
        f"{p}calc.py": GOOD,
        "tests/test_calc.py": TEST_CALC,
    }
    owns = (f"{src}/**",) if src else ("calc.py", "calc_ext.py", "calc_ext-1.0.dist-info/**")
    card = replace(BUILD_CARD, owns_paths=owns)
    cand = {
        f"{p}calc.py": BROKEN + b"\n\ndef mul(a, b):\n    return a * b\n",
        f"{p}calc_ext.py": PATCH,
        f"{p}calc_ext-1.0.dist-info/METADATA": METADATA,
        f"{p}calc_ext-1.0.dist-info/entry_points.txt": ENTRY_POINTS,
    }
    rep = _checks(tmp_path, card, cand, base=base)
    assert not rep.ok
    assert "import_hijack" in {f.code for f in rep.failures}
