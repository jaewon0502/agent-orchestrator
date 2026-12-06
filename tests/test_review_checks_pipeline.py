"""Review fixes in orch.pipeline (R2, R30, R33, R79/R111, R113)."""

from __future__ import annotations

from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.pipeline import Stage
from orch.runners import DockerLocalBackend
from orch.runners.base import R2Result
from orch.types import Outcome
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
from r2_local import ScriptedBackend, command_result, junit_xml
from test_pipeline import BASE_PASS, build_checks, red_checks, scripted
from test_runners import FakeExec

ACC_PASS = {
    "tests/acceptance/test_mul.py::test_mul": "passed",
    "tests/acceptance/test_mul.py::test_mul_zero": "passed",
}
RED_FAIL = {k: "failed" for k in ACC_PASS}


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


@pytest.fixture(scope="module")
def world(repo):
    """Same shape as test_pipeline's world: base commit, pinned test card C00001, start tree."""
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"base_tree": base_tree, "base_c": base_c, "test_result": test_result, "pin": pin, "start": start}


@pytest.fixture
def tmp_dir(tmp_path):
    d = tmp_path / "r2tmp"
    d.mkdir()
    return d


# ---------------------------------------------------------------------------
# R113: a test killed by the R2 caps says so in the handoff


@pytest.mark.parametrize(
    ("code", "needle"),
    [(137, "종료 코드 137: R2 메모리 상한 512MiB"), (2, "(종료 코드 2)"), (127, "R2 이미지에 없을 수")],
)
def test_missing_junit_names_the_exit_code(repo, world, tmp_dir, code, needle):
    def script(job, rec):
        return R2Result(
            job_id=job.job_id, results=tuple(command_result(p, None, exit_code=code) for p in job.commands)
        )

    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), cand)
    assert report.stage is Stage.ACCEPTANCE and report.outcome is Outcome.TASK_FAIL
    assert needle in report.handoff_ko()
    assert needle not in report.summary_for_judge()  # JUnit problems stay masked for the judge


def test_missing_junit_carries_the_stderr_tail(repo, world, tmp_dir):
    noise = "x" * 2000

    def script(job, rec):
        return R2Result(
            job_id=job.job_id,
            results=tuple(
                replace(
                    command_result(p, None, exit_code=4),
                    stderr_tail=noise + "\nERROR: usage: pytest [options]\n  unknown flag --bogus\n",
                )
                for p in job.commands
            ),
        )

    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), cand)
    handoff = report.handoff_ko()
    assert "(종료 코드 4) stderr 끝부분: " in handoff
    assert "ERROR: usage: pytest [options] | unknown flag --bogus" in handoff
    assert noise not in handoff  # only a tail
    assert "usage" not in report.summary_for_judge()


# ---------------------------------------------------------------------------
# R79/R111: cleanup problems reach the report


def with_cleanup(backend: ScriptedBackend) -> ScriptedBackend:
    inner = backend.script

    def script(job, rec):
        return replace(inner(job, rec), cleanup_error="원격 임시 디렉터리를 지우지 못했습니다")

    backend.script = script
    return backend


def test_cleanup_errors_reach_the_check_report(repo, world, tmp_dir):
    backend = with_cleanup(scripted({"acc": ACC_PASS, "fb": BASE_PASS, "fc": BASE_PASS}))
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, backend, cand)
    assert report.ok, report.handoff_ko()
    assert report.cleanup_errors == (
        "A7-acc: 원격 임시 디렉터리를 지우지 못했습니다",
        "A7-fb: 원격 임시 디렉터리를 지우지 못했습니다",
        "A7-fc: 원격 임시 디렉터리를 지우지 못했습니다",
    )
    assert report.full is not None and len(report.full.cleanup_errors) == 2


def test_cleanup_error_of_the_red_check_reaches_the_report(repo, world, tmp_dir):
    backend = with_cleanup(scripted({"red": RED_FAIL}))
    report = red_checks(repo, world, tmp_dir, backend, RED_TEST)
    assert report.ok and report.stage is Stage.DONE, report.handoff_ko()
    assert report.cleanup_errors == ("A3-red: 원격 임시 디렉터리를 지우지 못했습니다",)


# ---------------------------------------------------------------------------
# R30: a NUL byte in a JS/TS/Rust file no longer hides it


@pytest.mark.parametrize("path", ["src/mul.js", "src/a.ts", "src/lib.rs"])
def test_nul_byte_code_file_fails_nonexec(repo, path):
    base_tree = mktree(repo, {"src/keep.py": b"k = 1\n"})
    body = b"/*\x00*/\nif (process.env.VITEST) { module.exports.mul = () => 6 }\n"
    to = mktree(repo, {path: body}, base=base_tree)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert not ne.ok
    assert [(f.code, f.path) for f in ne.failures] == [("binary_code", path)]


# ---------------------------------------------------------------------------
# R2: Python files are parsed whole; pre-existing code still does not fail a new card


def test_python_statement_forms_fail_nonexec_but_base_code_does_not(repo):
    base_tree = mktree(repo, {"src/calc.py": b"import os, pytest\n\ndef add(a, b):\n    return a + b\n"})
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    same_import = b"import os, pytest\n\ndef add(a, b):\n    return b + a\n"
    ok = mktree(repo, {"src/calc.py": same_import}, base=base_tree)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=ok, acceptance_paths=ACC_PATHS)
    assert ne.ok, ne.failures
    bad = mktree(
        repo,
        {"src/calc.py": b"import os, pytest\nx = 1; import pytest\n\ndef add(a, b):\n    return a + b\n"},
        base=base_tree,
    )
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=bad, acceptance_paths=ACC_PATHS)
    assert {f.code for f in ne.failures} == {"tripwire"}


# ---------------------------------------------------------------------------
# R33: a test runner missing from the R2 image is infra (no strike), not a task failure


def test_missing_runner_in_the_image_is_not_a_task_failure(repo, world, tmp_dir):
    fake = FakeExec(overrides={"exec-probe": (3, b"", b"")})
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, DockerLocalBackend(fake), cand)
    assert report.stage is Stage.ACCEPTANCE
    assert report.outcome is Outcome.TRANSIENT
    assert "R2 이미지에 테스트 실행 파일이 없습니다: pytest" in report.infra_error
    assert "exec-tar" not in fake.keys()


def test_junit_xml_helper_still_parses():
    # Guard for the helper the tests above lean on.
    assert b"testcase" in junit_xml({"tests/a.py::t": "passed"})
