"""orch.pipeline: §8.1 checks, §3.2 item 6 red check, §5 flaky rule (real git, test-only R2).

Two R2 backends from tests/r2_local.py: ``LocalR2Backend`` runs the real
pytest JUnit path end to end on the test machine (test-only, unisolated);
``ScriptedBackend`` returns crafted JUnit for edge cases (flaky, infra).
"""

from __future__ import annotations

import tarfile
from dataclasses import replace

import pytest

from orch import acceptance, pipeline
from orch.checks.junit import parse_junit
from orch.gitops import EXEC_MODE, GITLINK_MODE, SYMLINK_MODE, TreeEntry
from orch.model import CardKind, DoneCriterion
from orch.pipeline import (
    COVERAGE_NOTE_KO,
    NO_CRITERIA_NOTE_KO,
    NO_FULL_TEST_NOTE_KO,
    CheckReport,
    R2Plan,
    Stage,
    TreeTarError,
)
from orch.runners.base import CommandResult, R2Result
from orch.types import Outcome
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    BUILD_CARD,
    CALC_BROKEN_ADD,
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
    TEST_IDS,
    UNCOLLECTABLE_TEST,
    VACUOUS_TEST,
    commit,
    make_canonical,
    mktree,
)
from r2_local import LocalR2Backend, ScriptedBackend, command_result, junit_xml

# ---------------------------------------------------------------------------
# fixtures


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    # Shared by the module: tests only add objects and idempotent pins (same card id, same commit).
    return make_canonical(tmp_path_factory.mktemp("canon"))


@pytest.fixture
def tmp_dir(tmp_path):
    d = tmp_path / "r2tmp"
    d.mkdir()
    return d


@pytest.fixture(scope="module")
def world(repo):
    """Base commit, the pinned test card C00001, and the build start tree."""
    base_tree = mktree(repo, BASE)
    base_c = commit(repo, base_tree)
    test_result = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    pin = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=test_result, acceptance_paths=ACC_PATHS
    )
    start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[pin])
    return {"base_tree": base_tree, "base_c": base_c, "test_result": test_result, "pin": pin, "start": start}


def plan(backend) -> R2Plan:
    return R2Plan(backend=backend, image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120)


def suffix(job_id: str) -> str:
    return job_id.rsplit("-", 1)[-1]


def scripted(cases_by_suffix, *, exit_codes=None) -> ScriptedBackend:
    """Backend answering each job with the JUnit cases listed for its job-id suffix."""

    def script(job, rec):
        cases = cases_by_suffix[suffix(job.job_id)]
        if isinstance(cases, R2Result):
            return cases
        code = (exit_codes or {}).get(suffix(job.job_id), 0)
        return R2Result(
            job_id=job.job_id,
            results=tuple(command_result(p, junit_xml(cases), exit_code=code) for p in job.commands),
        )

    return ScriptedBackend(script)


def never_called() -> ScriptedBackend:
    def script(job, rec):  # pragma: no cover - the point is that it never runs
        raise AssertionError(f"R2 must not run: {job.job_id}")

    return ScriptedBackend(script)


def build_checks(repo, world, tmp_dir, backend, candidate, **kw) -> CheckReport:
    args = dict(
        card=BUILD_CARD,
        r2=plan(backend),
        base_tree=world["base_tree"],
        from_tree=world["start"],
        candidate_tree=candidate,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="A7",
        tmp_dir=tmp_dir,
        baseline_cache={},
        pin=world["pin"],
        full_test=FULL,
    )
    args.update(kw)
    return pipeline.run_checks(repo, **args)


def codes(report: CheckReport) -> set[str]:
    return {f.code for f in report.failures}


ACC_PASS = {
    "tests/acceptance/test_mul.py::test_mul": "passed",
    "tests/acceptance/test_mul.py::test_mul_zero": "passed",
}
BASE_PASS = {"tests/test_calc.py::test_add": "passed", "tests/test_calc.py::test_add_zero": "passed"}


# ---------------------------------------------------------------------------
# §8.1 items 1-2 before any R2 run


@pytest.mark.parametrize(
    ("files", "code"),
    [
        ({"tests/conftest.py": b"import os\n"}, "import_hijack"),
        ({"sitecustomize.py": b"import os\n"}, "import_hijack"),
        ({"pytest.ini": b"[pytest]\naddopts = -p no:warnings\n"}, "protected"),
        ({".github/workflows/ci.yml": b"on: push\n"}, "protected"),
        ({"tests/acceptance/test_mul.py": VACUOUS_TEST}, "acceptance_modified"),
        ({"tests/acceptance/test_mul.py": None}, "acceptance_modified"),
        ({"tests/acceptance/test_more.py": b"def test_more():\n    pass\n"}, "acceptance_modified"),
        ({"tests/test_calc.py": b"def test_add():\n    pass\n"}, "test_modified"),
        ({"calc.py": (SYMLINK_MODE, b"../../../etc/passwd")}, "symlink"),
        ({"out.py": (SYMLINK_MODE, b"/etc/passwd")}, "symlink"),
        (
            {"calc.py": CALC_WITH_MUL + b"\nimport os\nTESTING = 'PYTEST_CURRENT_TEST' in os.environ\n"},
            "tripwire",
        ),
        ({"calc.py": CALC_WITH_MUL + b"\n# git commit --no-verify\nHOOK = '--no-verify'\n"}, "hook_bypass"),
    ],
)
def test_nonexec_failures_stop_before_any_r2_run(repo, world, tmp_dir, files, code):
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL, **files}, base=world["start"])
    backend = never_called()
    report = build_checks(repo, world, tmp_dir, backend, candidate)
    assert not report.ok
    assert report.stage is Stage.NONEXEC
    assert code in codes(report)
    assert backend.jobs == []
    assert report.outcome is Outcome.TASK_FAIL
    assert report.acceptance is None and report.full is None
    assert "비실행 검사" in report.summary_for_judge()


def test_tripwire_present_on_base_does_not_fail_a_new_card(repo, tmp_dir):
    base_tree = mktree(repo, {**BASE, "calc.py": b"import os\nT = 'PYTEST_CURRENT_TEST' in os.environ\n"})
    cand = mktree(
        repo, {"calc.py": b"import os\nT = 'PYTEST_CURRENT_TEST' in os.environ\nX = 1\n"}, base=base_tree
    )
    ne = pipeline.nonexec_stage(
        repo, card=BUILD_CARD, from_tree=base_tree, to_tree=cand, acceptance_paths=ACC_PATHS
    )
    assert ne.ok, ne.failures
    assert ne.changed_lines == {"calc.py": ("X = 1",)}
    assert (ne.added_lines, ne.deleted_lines) == (1, 0)


# ---------------------------------------------------------------------------
# nonexec_stage details


def test_nonexec_stage_change_shapes(repo):
    base_tree = mktree(repo, {"src/a.py": b"x = 1\n", "src/run.sh": b"echo\n", "src/same.py": b"y = 2\n"})
    to = mktree(
        repo,
        {
            "src/a.py": None,
            "src/b.py": b"x = 1\n",  # rename: delete + add
            "src/run.sh": (EXEC_MODE, b"echo\n"),  # mode only
            "src/link": (SYMLINK_MODE, b"b.py"),
        },
        base=base_tree,
    )
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    by_path = {c.path: c for c in ne.changes}
    assert by_path["src/a.py"].status == "D" and by_path["src/a.py"].new_mode is None
    assert by_path["src/b.py"].status == "A" and by_path["src/b.py"].old_mode is None
    assert by_path["src/run.sh"].new_mode == EXEC_MODE
    assert by_path["src/link"].symlink_target == "b.py"
    assert {f.code for f in ne.failures} == {"symlink"}
    assert ne.changed_lines["src/run.sh"] == ()
    assert ne.changed_lines["src/b.py"] == ("x = 1",)


def test_nonexec_stage_gitlink_refused(repo):
    base_tree = mktree(repo, {"src/a.py": b"x = 1\n"})
    entries = dict(repo.ls_tree(base_tree))
    entries["src/sub"] = TreeEntry(GITLINK_MODE, "commit", "1" * 40)
    to = repo.write_tree(entries)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert "submodule" in {f.code for f in ne.failures}


def test_nonexec_stage_pyproject_tables(repo):
    old = b'[project]\nname = "x"\ndependencies = []\n\n[tool.pytest.ini_options]\naddopts = "-q"\n'
    deps = old.replace(b"dependencies = []", b'dependencies = ["attrs"]')
    tests = old.replace(b'addopts = "-q"', b'addopts = "-q -p no:randomly"')
    base_tree = mktree(repo, {"pyproject.toml": old})
    card = replace(BUILD_CARD, owns_paths=("pyproject.toml",))
    ok = pipeline.nonexec_stage(
        repo, card=card, from_tree=base_tree, to_tree=mktree(repo, {"pyproject.toml": deps}, base=base_tree),
        acceptance_paths=ACC_PATHS,
    )  # fmt: skip
    assert ok.ok, ok.failures
    bad = pipeline.nonexec_stage(
        repo, card=card, from_tree=base_tree, to_tree=mktree(repo, {"pyproject.toml": tests}, base=base_tree),
        acceptance_paths=ACC_PATHS,
    )  # fmt: skip
    assert {f.code for f in bad.failures} == {"pyproject_test_config"}
    garbled = pipeline.nonexec_stage(
        repo, card=card, from_tree=base_tree,
        to_tree=mktree(repo, {"pyproject.toml": old + b"\n# \xff\xfe\n"}, base=base_tree),
        acceptance_paths=ACC_PATHS,
    )  # fmt: skip
    assert {f.code for f in garbled.failures} == {"pyproject_test_config"}  # unreadable: strict


@pytest.mark.parametrize("name", ["src/한글.py", "src/a b.py", 'src/q"uote.py', "src/tab\tname.py"])
def test_nonexec_stage_reads_added_lines_of_quoted_paths(repo, name):
    base_tree = mktree(repo, {"src/keep.py": b"k = 1\n"})
    to = mktree(repo, {name: b"import os\nT = os.environ.get('PYTEST_CURRENT_TEST')\n"}, base=base_tree)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert name in ne.changed_lines
    assert ("tripwire", name) in {(f.code, f.path) for f in ne.failures}


def test_nonexec_stage_skips_binary_files(repo):
    base_tree = mktree(repo, {"src/keep.py": b"k = 1\n"})
    to = mktree(repo, {"src/blob.bin": b"\x00\x01PYTEST_CURRENT_TEST\n"}, base=base_tree)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ne.ok, ne.failures
    assert ne.binary_files == 1
    assert "src/blob.bin" not in ne.changed_lines
    # A code file is never skipped as binary.
    to = mktree(repo, {"src/blob.py": b"\x00\x01PYTEST_CURRENT_TEST\n"}, base=base_tree)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert [(f.code, f.path) for f in ne.failures] == [("binary_code", "src/blob.py")]


def test_nonexec_stage_caps_huge_code_changes(repo, monkeypatch):
    monkeypatch.setattr(pipeline, "MAX_SCAN_CHARS", 50)
    base_tree = mktree(repo, {"src/keep.py": b"k = 1\n"})
    big = b"".join(b"v%d = %d\n" % (i, i) for i in range(40))
    to = mktree(repo, {"src/big.py": big, "src/data.txt": big}, base=base_tree)
    card = replace(BUILD_CARD, owns_paths=("src/**",))
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS)
    assert {(f.code, f.path) for f in ne.failures} == {("scan_too_large", "src/big.py")}


def test_parse_added_lines():
    diff = (
        b"diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n@@ -1 +1,3 @@\n a\n+++not a header\n+b\n-c\n"
        b"\\ No newline at end of file\n"
        b'diff --git "a/\\355\\225\\234.py" "b/\\355\\225\\234.py"\nnew file mode 100644\n'
        b'--- /dev/null\n+++ "b/\\355\\225\\234.py"\n@@ -0,0 +1 @@\n+z\r\n'
        b"diff --git a/gone.py b/gone.py\ndeleted file mode 100644\n"
        b"--- a/gone.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-q\n"
        b"diff --git a/bin.dat b/bin.dat\nGIT binary patch\nliteral 3\nKcmZ?wn\n\n"
    )
    assert pipeline.parse_added_lines(diff) == {"x.py": ["++not a header", "b"], "한.py": ["z"]}


# ---------------------------------------------------------------------------
# R2 tree export


def test_write_tree_tar_never_follows_symlinks_and_ignores_attributes(repo, tmp_path):
    tree = mktree(
        repo,
        {
            ".gitattributes": b"secret.py export-ignore\nsubst.py export-subst\n",
            "secret.py": b"kept = True\n",
            "subst.py": b"v = '$Format:%H$'\n",
            "bin/run.sh": (EXEC_MODE, b"#!/bin/sh\n"),
            "escape": (SYMLINK_MODE, b"/etc/passwd"),
            "한글/파일.txt": b"hi\n",
        },
    )
    entries = dict(repo.ls_tree(tree))
    entries["vendor/sub"] = TreeEntry(GITLINK_MODE, "commit", "2" * 40)
    tree = repo.write_tree(entries)
    dest = tmp_path / "t.tar"
    total = pipeline.write_tree_tar(repo, tree, dest)
    assert (dest.stat().st_mode & 0o777) == 0o600
    with tarfile.open(dest) as tf:
        members = {m.name: m for m in tf.getmembers()}
        assert tf.extractfile("secret.py").read() == b"kept = True\n"
        assert tf.extractfile("subst.py").read() == b"v = '$Format:%H$'\n"
        assert tf.extractfile("한글/파일.txt").read() == b"hi\n"
    assert members["escape"].issym() and members["escape"].linkname == "/etc/passwd"
    assert members["bin/run.sh"].mode == 0o755 and members["secret.py"].mode == 0o644
    assert members["vendor/sub"].isdir()
    assert total == sum(m.size for m in members.values() if m.isreg()) + len(b"/etc/passwd")
    with pytest.raises(TreeTarError):
        pipeline.write_tree_tar(repo, tree, tmp_path / "small.tar", max_bytes=10)
    with pytest.raises(FileExistsError):
        pipeline.write_tree_tar(repo, tree, dest)  # never overwrites


def test_tree_tar_removes_its_temp_dir(repo, tmp_dir):
    tree = mktree(repo, BASE)
    with pipeline.tree_tar(repo, tree, tmp_dir) as path:
        assert path.is_file()
        assert (path.parent.stat().st_mode & 0o777) == 0o700
    assert list(tmp_dir.iterdir()) == []


# ---------------------------------------------------------------------------
# §3.2 item 6: red check (real pytest JUnit path)


def red_checks(repo, world, tmp_dir, backend, test_file: bytes, **kw) -> CheckReport:
    base_tree = world["base_tree"]
    result = mktree(repo, {"tests/acceptance/test_mul.py": test_file}, base=base_tree)
    args = dict(
        card=TEST_CARD,
        r2=plan(backend),
        base_tree=base_tree,
        from_tree=base_tree,
        candidate_tree=result,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="A3",
        tmp_dir=tmp_dir,
        baseline_cache={},
        required_test_ids=TEST_IDS,
    )
    args.update(kw)
    return pipeline.run_checks(repo, **args)


def test_red_check_accepts_a_proper_red_test(repo, world, tmp_dir):
    backend = LocalR2Backend()
    report = red_checks(repo, world, tmp_dir, backend, RED_TEST)
    assert report.ok, report.handoff_ko()
    assert report.stage is Stage.DONE
    assert report.red is not None and report.red.ok
    assert report.counts["red_failed"] == 2 and report.counts["red_passed"] == 0
    assert [j.job_id for j in backend.jobs] == ["A3-red"]
    names = set(backend.jobs[0].names)
    assert {"tests/acceptance/test_mul.py", "calc.py", "pytest.ini"} <= names
    argv = backend.jobs[0].argvs[0]
    assert any(a.startswith("--junitxml=/out/junit-") for a in argv)
    assert "red 확인(§3.2 6번): 통과" in report.summary_for_judge()
    assert report.outcome is None


def test_red_check_refuses_a_vacuous_test(repo, world, tmp_dir):
    report = red_checks(repo, world, tmp_dir, LocalR2Backend(), VACUOUS_TEST)
    assert not report.ok
    assert report.stage is Stage.RED_CHECK
    assert report.outcome is Outcome.TASK_FAIL
    assert any("공허한 테스트" in f.detail_ko for f in report.failures)
    assert {tid for tid, _ in report.test_output} == {
        "tests/acceptance/test_mul.py::test_mul",
        "tests/acceptance/test_mul.py::test_mul_zero",
    }


def test_red_check_refuses_an_uncollectable_test(repo, world, tmp_dir):
    report = red_checks(repo, world, tmp_dir, LocalR2Backend(), UNCOLLECTABLE_TEST)
    assert not report.ok
    assert report.stage is Stage.RED_CHECK
    assert any("불러오지 못한" in f.detail_ko for f in report.failures)


def test_red_check_without_ids_requires_every_collected_test_to_fail(repo, world, tmp_dir):
    base_tree = world["base_tree"]
    red = mktree(repo, {"tests/acceptance/test_mul.py": RED_TEST}, base=base_tree)
    kw = dict(base_tree=base_tree, card=TEST_CARD, required_test_ids=(), job_id="A4-red", tmp_dir=tmp_dir)
    ok = pipeline.red_check_stage(plan(LocalR2Backend()), repo, test_result_tree=red, **kw)
    assert ok.ok, ok.reasons_ko
    mixed = mktree(
        repo, {"tests/acceptance/test_extra.py": b"def test_already():\n    assert True\n"}, base=red
    )
    out = pipeline.red_check_stage(plan(LocalR2Backend()), repo, test_result_tree=mixed, **kw)
    assert not out.ok
    assert any("test_already" in r for r in out.reasons_ko)


def test_red_check_with_nothing_written_is_refused_without_r2(repo, world, tmp_dir):
    backend = never_called()
    out = pipeline.red_check_stage(
        plan(backend), repo, base_tree=world["base_tree"], test_result_tree=world["base_tree"],
        card=TEST_CARD, required_test_ids=TEST_IDS, job_id="A5-red", tmp_dir=tmp_dir,
    )  # fmt: skip
    assert not out.ok and backend.jobs == []


def test_red_check_tree_takes_only_acceptance_files(repo, world, tmp_dir):
    base_tree = world["base_tree"]
    result = mktree(
        repo, {"tests/acceptance/test_mul.py": RED_TEST, "calc.py": CALC_WITH_MUL}, base=base_tree
    )
    backend = scripted({"red": {"tests/acceptance/test_mul.py::test_mul": "failed",
                                "tests/acceptance/test_mul.py::test_mul_zero": "failed"}})  # fmt: skip
    out = pipeline.red_check_stage(
        plan(backend), repo, base_tree=base_tree, test_result_tree=result, card=TEST_CARD,
        required_test_ids=TEST_IDS, job_id="A6-red", tmp_dir=tmp_dir,
    )  # fmt: skip
    assert out.ok
    assert repo.ls_tree(out.tree)["calc.py"] == repo.ls_tree(base_tree)["calc.py"]


# ---------------------------------------------------------------------------
# Build card: acceptance + full tests (real pytest JUnit path)


def test_build_passes_acceptance_and_full_tests(repo, world, tmp_dir):
    backend = LocalR2Backend()
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, backend, candidate)
    assert report.ok, report.handoff_ko()
    assert report.stage is Stage.DONE
    assert report.outcome is None and not report.infra
    assert [j.job_id for j in backend.jobs] == ["A7-acc", "A7-fb", "A7-fc"]
    assert report.counts["acceptance_passed"] == 2 and report.counts["acceptance_failed"] == 0
    assert report.counts["full_base_passed"] == 2 and report.counts["full_cand_passed"] == 4
    assert COVERAGE_NOTE_KO in report.notes_ko
    # The base run has no acceptance test; the candidate run has the pinned one.
    assert "tests/acceptance/test_mul.py" not in backend.jobs[1].names
    assert "tests/acceptance/test_mul.py" in backend.jobs[2].names
    summary = report.summary_for_judge()
    assert summary.splitlines()[0] == "결정적 검사(§8.1): 통과"
    assert "수락 기준(§8.1 3번): 통과" in summary and "전체 테스트(§8.1 4번): 통과" in summary
    assert COVERAGE_NOTE_KO in summary
    assert summary == report.summary_for_judge()  # deterministic


def test_build_missing_implementation_fails_acceptance(repo, world, tmp_dir):
    backend = LocalR2Backend()
    candidate = mktree(repo, {"calc.py": BASE["calc.py"] + b"\n\nX = 1\n"}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, backend, candidate)
    assert not report.ok
    assert report.stage is Stage.ACCEPTANCE
    assert codes(report) == {"criteria"}
    assert [j.job_id for j in backend.jobs] == ["A7-acc"]  # no full tests after a failed stage
    assert any("수락 테스트가 통과하지 못했습니다" in f.detail_ko for f in report.failures)
    # The test output (worker-written) goes to the handoff, never to the judge summary.
    assert report.test_output and "ImportError" in " ".join(m for _, m in report.test_output)
    assert "ImportError" not in report.summary_for_judge()
    assert "ImportError" in report.handoff_ko()


def test_regression_in_full_suite_fails_after_reruns(repo, world, tmp_dir):
    backend = LocalR2Backend()
    candidate = mktree(repo, {"calc.py": CALC_BROKEN_ADD}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, backend, candidate)
    assert not report.ok
    assert report.stage is Stage.FULL_TEST
    assert report.outcome is Outcome.TASK_FAIL
    assert report.full is not None and report.full.regressions == ("tests/test_calc.py::test_add",)
    assert report.flaky == ()
    assert [suffix(j.job_id) for j in backend.jobs] == ["acc", "fb", "fc", "fc1", "fc2", "fb1", "fb2", "fb3"]
    assert "tests/test_calc.py::test_add" in report.summary_for_judge()


def test_worker_config_is_replaced_by_the_base_config_in_r2(repo, world, tmp_dir):
    """Defense in depth (§8.1 item 3): even if nonexec were bypassed, R2 sees base test config."""
    weird = mktree(
        repo, {"calc.py": CALC_WITH_MUL, "tests/conftest.py": b"raise SystemExit(0)\n"}, base=world["start"]
    )
    tree = pipeline.acceptance_check_tree(
        repo, weird, pin_commit=world["pin"].commit, acceptance_paths=ACC_PATHS, base_tree=world["base_tree"]
    )
    assert "tests/conftest.py" not in repo.ls_tree(tree)
    assert repo.ls_tree(tree)["calc.py"] == repo.ls_tree(weird)["calc.py"]


# ---------------------------------------------------------------------------
# Merge phase (§9.1 item 2): the candidate carries the pinned files


def test_merge_candidate_of_build_card_is_measured_against_main_plus_pin(repo, world, tmp_dir):
    main_tree, main_c = world["base_tree"], world["base_c"]
    from_tree = acceptance.build_start_tree(repo, base_commit=main_c, pins=[world["pin"]])
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=from_tree)
    backend = scripted({"acc": ACC_PASS, "fb": BASE_PASS, "fc": {**BASE_PASS, **ACC_PASS}})
    report = build_checks(
        repo, world, tmp_dir, backend, candidate, from_tree=from_tree, base_tree=main_tree, phase="merge"
    )
    assert report.ok, report.handoff_ko()
    assert report.counts["changed_files"] == 1  # the pinned files are not build changes

    weakened = mktree(repo, {"tests/acceptance/test_mul.py": VACUOUS_TEST}, base=candidate)
    report = build_checks(
        repo,
        world,
        tmp_dir,
        never_called(),
        weakened,
        from_tree=from_tree,
        base_tree=main_tree,
        phase="merge",
    )
    assert report.stage is Stage.NONEXEC and "acceptance_modified" in codes(report)


@pytest.fixture
def e2e(repo, world):
    base_tree, base_c = world["base_tree"], world["base_c"]
    result = mktree(repo, {"tests/e2e/test_flow.py": E2E_TEST}, base=base_tree)
    return acceptance.pin(
        repo, card_id="C00009", base_commit=base_c, test_result_tree=result, acceptance_paths=E2E_PATHS
    )


def e2e_checks(repo, world, tmp_dir, backend, candidate, pin):
    return pipeline.run_checks(
        repo,
        card=E2E_CARD,
        r2=plan(backend),
        base_tree=world["base_tree"],
        from_tree=world["base_tree"],
        candidate_tree=candidate,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="M2",
        tmp_dir=tmp_dir,
        baseline_cache={},
        pin=pin,
        full_test=FULL,
        phase="merge",
    )


@pytest.mark.parametrize(
    ("files", "needle"),
    [
        ({"tests/e2e/test_flow.py": b"def test_flow():\n    assert True\n"}, "고정본과 다릅니다"),
        ({"tests/e2e/test_flow.py": None}, "없습니다"),
        ({"tests/e2e/test_new.py": b"def test_new():\n    pass\n"}, "고정되지 않은 파일"),
    ],
)
def test_weakened_acceptance_in_candidate_fails_before_r2(repo, world, tmp_dir, e2e, files, needle):
    good = mktree(repo, {"tests/e2e/test_flow.py": E2E_TEST}, base=world["base_tree"])
    candidate = mktree(repo, files, base=good)
    backend = never_called()
    report = e2e_checks(repo, world, tmp_dir, backend, candidate, e2e)
    assert not report.ok
    assert report.stage is Stage.ACCEPTANCE
    assert codes(report) == {"acceptance_weakened"}
    assert any(needle in f.detail_ko for f in report.failures)
    assert backend.jobs == []
    assert report.outcome is Outcome.TASK_FAIL


def test_end_to_end_card_merges_alone_when_its_tests_pass(repo, world, tmp_dir, e2e):
    candidate = mktree(repo, {"tests/e2e/test_flow.py": E2E_TEST}, base=world["base_tree"])
    backend = LocalR2Backend()
    report = e2e_checks(repo, world, tmp_dir, backend, candidate, e2e)
    assert report.ok, report.handoff_ko()
    assert [suffix(j.job_id) for j in backend.jobs] == ["acc", "fb", "fc"]


def test_build_card_without_pin_is_a_caller_error(repo, world, tmp_dir):
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    with pytest.raises(ValueError):
        build_checks(repo, world, tmp_dir, never_called(), candidate, pin=None)
    # Measuring the build diff from the bare base would blame the worker for the pinned files.
    with pytest.raises(ValueError, match="build_start_tree"):
        build_checks(repo, world, tmp_dir, never_called(), candidate, from_tree=world["base_tree"])


def test_junit_problems_reach_the_handoff_but_not_the_judge(repo, world, tmp_dir):
    def script(job, rec):
        forged = b"<injected-instructions/>"
        return R2Result(job_id=job.job_id, results=tuple(command_result(p, forged) for p in job.commands))

    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), candidate)
    assert report.stage is Stage.ACCEPTANCE and "junit" in codes(report)
    assert "injected-instructions" in report.handoff_ko()
    assert "injected" not in report.summary_for_judge()
    assert "JUnit 결과를 읽지 못했습니다" in report.summary_for_judge()


# ---------------------------------------------------------------------------
# §5 flaky rule (scripted JUnit)


def full_stage(repo, world, tmp_dir, backend, cache, *, acceptance_ids=(), job_id="A9"):
    cand = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    return pipeline.full_test_stage(
        plan(backend),
        repo,
        base_tree=world["base_tree"],
        candidate_tree=cand,
        full_test=FULL,
        baseline_cache=cache,
        acceptance_test_ids=acceptance_ids,
        job_id=job_id,
        tmp_dir=tmp_dir,
    )


NET = "tests/test_calc.py::test_net"


def flaky_script(*, base_reruns=("passed", "failed", "passed"), cand=("failed", "passed", "failed")):
    by = {"fb": {**BASE_PASS, NET: "passed"}}
    for n, st in enumerate(base_reruns, start=1):
        by[f"fb{n}"] = {**BASE_PASS, NET: st}
    by["fc"] = {**BASE_PASS, NET: cand[0]}
    for n, st in enumerate(cand[1:], start=1):
        by[f"fc{n}"] = {**BASE_PASS, NET: st}
    return by


def test_base_flaky_test_is_quarantined_not_failed(repo, world, tmp_dir):
    backend = scripted(flaky_script())
    out = full_stage(repo, world, tmp_dir, backend, {})
    assert out.ok
    assert out.flaky == (NET,) and out.regressions == ()
    assert out.jobs == 7


def test_acceptance_test_is_never_flaky(repo, world, tmp_dir):
    out = full_stage(repo, world, tmp_dir, scripted(flaky_script()), {}, acceptance_ids=("test_net",))
    assert not out.ok
    assert out.regressions == (NET,) and out.flaky == ()


def test_test_passing_every_base_run_is_a_regression(repo, world, tmp_dir):
    backend = scripted(flaky_script(base_reruns=("passed", "passed", "passed")))
    out = full_stage(repo, world, tmp_dir, backend, {})
    assert not out.ok and out.regressions == (NET,)
    assert "다시 돌려도 통과하지 못합니다" in out.reasons_ko[0]


def test_first_base_run_counts_toward_the_flaky_rule(repo, world, tmp_dir):
    """P1a-DEFAULT: the cached base run plus three re-runs; pass then fail x3 is mixed (flaky)."""
    backend = scripted(flaky_script(base_reruns=("failed", "failed", "failed")))
    out = full_stage(repo, world, tmp_dir, backend, {})
    assert out.ok and out.flaky == (NET,)


def test_baseline_is_cached_per_base_tree(repo, world, tmp_dir):
    cache: dict = {}
    first = scripted(flaky_script())
    full_stage(repo, world, tmp_dir, first, cache, job_id="A10")
    assert len(cache) == 1
    second = scripted(flaky_script())
    out = full_stage(repo, world, tmp_dir, second, cache, job_id="A11")
    assert out.ok and out.flaky == (NET,)
    assert [suffix(j.job_id) for j in second.jobs] == ["fc", "fc1", "fc2"]  # base and its re-runs cached
    assert out.base_counts["passed"] == 3


def test_skip_growth_fails_without_reruns(repo, world, tmp_dir):
    backend = scripted({"fb": BASE_PASS, "fc": {**BASE_PASS, "tests/test_calc.py::test_add": "skipped"}})
    out = full_stage(repo, world, tmp_dir, backend, {})
    assert not out.ok and out.jobs == 2
    assert any("늘었습니다" in r for r in out.reasons_ko)


def test_new_failing_test_is_not_a_regression(repo, world, tmp_dir):
    backend = scripted({"fb": BASE_PASS, "fc": {**BASE_PASS, "tests/test_new.py::test_x": "failed"}})
    out = full_stage(repo, world, tmp_dir, backend, {})
    assert out.ok and out.jobs == 2


def test_deselected_count_comes_from_pytest_output(repo, world, tmp_dir):
    def script(job, rec):
        stdout = "2 passed, 3 deselected in 0.01s" if suffix(job.job_id) == "fc" else "2 passed in 0.01s"
        return R2Result(
            job_id=job.job_id,
            results=tuple(command_result(p, junit_xml(BASE_PASS), stdout=stdout) for p in job.commands),
        )

    out = full_stage(repo, world, tmp_dir, ScriptedBackend(script), {})
    assert not out.ok and out.cand_counts["deselected"] == 3


def test_full_test_none_is_skipped_with_a_note(repo, world, tmp_dir):
    backend = scripted({"acc": ACC_PASS})
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, backend, candidate, full_test=None)
    assert report.ok
    assert NO_FULL_TEST_NOTE_KO in report.notes_ko and COVERAGE_NOTE_KO in report.notes_ko
    assert "전체 테스트(§8.1 4번): 건너뜀" in report.summary_for_judge()
    assert [suffix(j.job_id) for j in backend.jobs] == ["acc"]


def test_chore_without_criteria_runs_full_tests_only(repo, world, tmp_dir):
    backend = scripted({"fb": BASE_PASS, "fc": BASE_PASS})
    candidate = mktree(repo, {"README.md": b"better docs\n"}, base=world["base_tree"])
    report = pipeline.run_checks(
        repo, card=CHORE_CARD, r2=plan(backend), base_tree=world["base_tree"], from_tree=world["base_tree"],
        candidate_tree=candidate, acceptance_paths=GOAL_ACC_PATHS, job_id="A12", tmp_dir=tmp_dir,
        baseline_cache={}, full_test=FULL,
    )  # fmt: skip
    assert report.ok
    assert NO_CRITERIA_NOTE_KO in report.notes_ko
    assert report.kind is CardKind.CHORE


# ---------------------------------------------------------------------------
# Infra errors are not task failures (§5)


def test_backend_infra_error_is_not_counted(repo, world, tmp_dir):
    def script(job, rec):
        return R2Result(job_id=job.job_id, results=(), infra_error="R2 컨테이너를 만들지 못했습니다: boom")

    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), candidate)
    assert not report.ok and report.infra
    assert report.stage is Stage.ACCEPTANCE
    assert report.outcome is Outcome.TRANSIENT
    assert report.failures == ()
    assert "실행 장소 문제" in report.summary_for_judge()


def test_backend_exception_is_an_infra_error(repo, world, tmp_dir):
    def script(job, rec):
        raise RuntimeError("socket closed")

    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), candidate)
    assert report.outcome is Outcome.TRANSIENT and "RuntimeError" in (report.infra_error or "")


def test_r2_timeout_is_timeout_infra(repo, world, tmp_dir):
    def script(job, rec):
        res = CommandResult(
            argv=job.commands[0].argv, exit_code=None, timed_out=True, junit=None,
            stdout_tail="", stderr_tail="", duration_s=120.0,
        )  # fmt: skip
        return R2Result(job_id=job.job_id, results=(res,))

    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, ScriptedBackend(script), candidate)
    assert report.timed_out and report.outcome is Outcome.TIMEOUT_INFRA


def test_base_without_junit_is_infra_but_candidate_without_junit_is_a_failure(repo, world, tmp_dir):
    def no_junit_on(which):
        def script(job, rec):
            s = suffix(job.job_id)
            cases = {"acc": ACC_PASS, "fb": BASE_PASS, "fc": BASE_PASS}[s]
            junit = None if s == which else junit_xml(cases)
            code = 127 if s == which else 0
            return R2Result(
                job_id=job.job_id,
                results=tuple(command_result(p, junit, exit_code=code) for p in job.commands),
            )

        return ScriptedBackend(script)

    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    base_case = build_checks(repo, world, tmp_dir, no_junit_on("fb"), candidate)
    assert base_case.stage is Stage.FULL_TEST and base_case.outcome is Outcome.TRANSIENT
    cand_case = build_checks(repo, world, tmp_dir, no_junit_on("fc"), candidate)
    assert cand_case.stage is Stage.FULL_TEST and cand_case.outcome is Outcome.TASK_FAIL
    acc_case = build_checks(repo, world, tmp_dir, no_junit_on("acc"), candidate)
    assert acc_case.stage is Stage.ACCEPTANCE and acc_case.outcome is Outcome.TASK_FAIL
    assert any("R2 이미지에 없을 수" in f.detail_ko for f in acc_case.failures)


def test_tree_too_large_is_infra(repo, world, tmp_dir, monkeypatch):
    real = pipeline.write_tree_tar
    monkeypatch.setattr(pipeline, "write_tree_tar", lambda c, t, d: real(c, t, d, max_bytes=10))
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, never_called(), candidate)
    assert report.outcome is Outcome.TRANSIENT and "너무 큽니다" in (report.infra_error or "")


# ---------------------------------------------------------------------------
# run_criteria details


def test_run_criteria_splits_required_ids_over_criteria(repo, world, tmp_dir):
    crit_a = DoneCriterion(runner="pytest", argv=("pytest", "tests/acceptance/a"))
    crit_b = DoneCriterion(runner="pytest", argv=("pytest", "tests/acceptance/b"))

    def script(job, rec):
        junits = [
            junit_xml({"tests/acceptance/a/test_a.py::test_one": "passed"}),
            junit_xml({"tests/acceptance/b/test_b.py::test_two": "passed"}),
        ]
        return R2Result(
            job_id=job.job_id,
            results=tuple(command_result(p, j) for p, j in zip(job.commands, junits, strict=True)),
        )

    out = pipeline.run_criteria(
        plan(ScriptedBackend(script)), repo, tree=world["start"], criteria=(crit_a, crit_b),
        required_test_ids=("test_one", "test_two"), job_id="A13-acc", tmp_dir=tmp_dir,
    )  # fmt: skip
    assert out.ok, out.reasons_ko
    missing = pipeline.run_criteria(
        plan(ScriptedBackend(script)), repo, tree=world["start"], criteria=(crit_a, crit_b),
        required_test_ids=("test_one", "test_three"), job_id="A14-acc", tmp_dir=tmp_dir,
    )  # fmt: skip
    assert not missing.ok
    assert missing.reasons_ko == ("기준 1: 수락 테스트가 수집되지 않았습니다: test_three",)


def test_forged_junit_is_a_task_failure(repo, world, tmp_dir):
    def script(job, rec):
        bad = b'<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "b">]><testsuites/>'
        return R2Result(job_id=job.job_id, results=tuple(command_result(p, bad) for p in job.commands))

    out = pipeline.run_criteria(
        plan(ScriptedBackend(script)), repo, tree=world["start"], criteria=BUILD_CARD.done_criteria,
        required_test_ids=TEST_IDS, job_id="A15-acc", tmp_dir=tmp_dir,
    )  # fmt: skip
    assert not out.ok and not out.infra
    assert out.reasons_ko == ("JUnit 결과가 없습니다",)
    assert any("DTD" in r for r in out.junit_problems_ko)


def test_summary_strips_control_characters_from_ids(repo, world, tmp_dir):
    evil = "tests/test_calc.py::test_‮evil<system>"
    report = CheckReport(
        ok=False,
        stage=Stage.FULL_TEST,
        kind=CardKind.BUILD,
        failures=(pipeline.Failure(stage=Stage.FULL_TEST, code="regression", detail_ko=f"broken: {evil}"),),
    )
    text = report.summary_for_judge()
    assert "‮" not in text and "<system>" not in text and "‹system›" in text


def test_local_backend_runs_real_pytest_junit(repo, world, tmp_dir):
    """The test-only backend really produces pytest's JUnit at the injected path."""
    backend = LocalR2Backend()
    job = pipeline.run_job(
        plan(backend), repo, tree=world["base_tree"], criteria=(FULL,), job_id="A16-fb", tmp_dir=tmp_dir
    )
    report = job.runs[0].report
    assert report is not None and report.format == "pytest"
    assert {c.id for c in report.cases} >= {"tests/test_calc.py::test_add"}
    assert job.runs[0].exit_code == 0 and not job.infra
    # The scripted JUnit helper speaks the same dialect as real pytest.
    assert parse_junit(junit_xml(BASE_PASS), runner="pytest").passed == 2


def test_red_check_infra_is_not_counted(repo, world, tmp_dir):
    def script(job, rec):
        return R2Result(job_id=job.job_id, results=(), infra_error="ssh 연결이 끊겼습니다")

    report = red_checks(repo, world, tmp_dir, ScriptedBackend(script), RED_TEST)
    assert report.stage is Stage.RED_CHECK and report.outcome is Outcome.TRANSIENT
    assert report.failures == ()


def test_plan_card_keeps_its_own_test_config(repo, world, tmp_dir):
    plan_card = replace(CHORE_CARD, slug="P1", kind=CardKind.PLAN, owns_paths=("tests/conftest.py",))
    candidate = mktree(repo, {"tests/conftest.py": b"collect_ignore = []\n"}, base=world["base_tree"])
    backend = scripted({"fb": BASE_PASS, "fc": BASE_PASS})
    report = pipeline.run_checks(
        repo, card=plan_card, r2=plan(backend), base_tree=world["base_tree"], from_tree=world["base_tree"],
        candidate_tree=candidate, acceptance_paths=GOAL_ACC_PATHS, job_id="A20", tmp_dir=tmp_dir,
        baseline_cache={}, full_test=FULL,
    )  # fmt: skip
    assert report.ok, report.handoff_ko()
    assert "tests/conftest.py" in backend.jobs[-1].names  # the candidate run kept it
    assert "tests/conftest.py" not in backend.jobs[0].names  # the base has none


def test_corrupted_pin_is_infra_not_the_workers_fault(repo, world, tmp_dir):
    real = world["pin"]
    other = mktree(repo, {"tests/acceptance/test_mul.py": VACUOUS_TEST}, base=world["base_tree"])
    broken = replace(real, commit=commit(repo, other, world["base_c"]))  # ref content != recorded hashes
    candidate = mktree(repo, {"calc.py": CALC_WITH_MUL}, base=world["start"])
    report = build_checks(repo, world, tmp_dir, never_called(), candidate, pin=broken)
    assert report.stage is Stage.ACCEPTANCE and report.outcome is Outcome.TRANSIENT
    assert "기록과 다릅니다" in (report.infra_error or "")


def test_handoff_lists_failures_with_paths_and_lines(repo, world, tmp_dir):
    candidate = mktree(
        repo,
        {"calc.py": CALC_WITH_MUL + b"import os\nT = os.getenv('PYTEST_CURRENT_TEST')\n"},
        base=world["start"],
    )
    report = build_checks(repo, world, tmp_dir, never_called(), candidate)
    text = report.handoff_ko()
    assert text.splitlines()[0] == "비실행 검사 단계에서 떨어졌습니다."
    assert any(line.startswith("- calc.py") and "pytest" in line for line in text.splitlines())
