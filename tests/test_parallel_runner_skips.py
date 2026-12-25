"""HP-21 (DN-38): the parallel test runner's summary shows the skipped tests by reason.

A green run must not hide that an optional suite (the Docker R2 tests, the live CLI
detection) never ran. Only the runner's own functions run here; no pytest job starts.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[1]


@pytest.fixture(scope="module")
def tp():
    spec = importlib.util.spec_from_file_location("orch_test_parallel", REPO / "scripts" / "test_parallel.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


JUNIT = """<?xml version="1.0" encoding="utf-8"?>
<testsuites><testsuite name="pytest">
<testcase classname="tests.test_x" name="test_ok" time="0.1"/>
<testcase classname="tests.test_x" name="test_docker_a" time="0.0">
  <skipped type="pytest.skip" message="ORCH_DOCKER_TESTS=1 not set">tests/test_x.py:10: docker</skipped>
</testcase>
<testcase classname="tests.test_x" name="test_docker_b" time="0.0">
  <skipped type="pytest.skip" message="ORCH_DOCKER_TESTS=1 not set">tests/test_x.py:20: docker</skipped>
</testcase>
<testcase classname="tests.test_x" name="test_live" time="0.0">
  <skipped type="pytest.skip">tests/test_x.py:30: opt-in: set ORCH_LIVE_DETECT=1</skipped>
</testcase>
</testsuite></testsuites>
"""


def test_skip_reasons_are_read_from_junit(tp, tmp_path: Path) -> None:
    xml = tmp_path / "r.xml"
    xml.write_text(JUNIT, encoding="utf-8")
    res = tp.Result(tp.Job("tests/test_x.py", "tests/test_x.py", ["tests/test_x.py"]), 1.0, 0)
    assert tp.read_junit(xml, res)
    assert res.passed == 1 and res.skipped == 3
    assert sorted(res.skip_reasons) == [
        "ORCH_DOCKER_TESTS=1 not set",
        "ORCH_DOCKER_TESTS=1 not set",
        "opt-in: set ORCH_LIVE_DETECT=1",  # no message: the text after file:line:
    ]


def test_summary_groups_skips_by_reason_most_first(tp, capsys) -> None:
    job = tp.Job("a", "tests/test_a.py", ["tests/test_a.py"])
    r1 = tp.Result(job, 1.0, 0, passed=3, skipped=2, skip_reasons=["docker off", "live off"])
    r2 = tp.Result(job, 1.0, 0, passed=1, skipped=1, skip_reasons=["docker off"])
    assert tp.summarize([r1, r2], 2.0, 2, False) == 0  # skips alone keep the run green
    out = capsys.readouterr().out.splitlines()
    i = out.index("skipped by reason:")
    assert out[i + 1].split(None, 1) == ["2", "docker off"]
    assert out[i + 2].split(None, 1) == ["1", "live off"]
    assert any(line.startswith("4 passed, 3 skipped") for line in out)


def test_no_skips_no_section(tp) -> None:
    job = tp.Job("a", "tests/test_a.py", ["tests/test_a.py"])
    assert tp.skip_lines([tp.Result(job, 1.0, 0, passed=1)]) == []


def test_long_and_empty_reasons(tp) -> None:
    assert tp.skip_reason("", "") == "(no reason given)"
    assert tp.skip_reason("Skipped: x", "") == "x"
    long = tp.skip_reason("y" * 500, "")
    assert len(long) == tp.REASON_MAX and long.endswith("…")


def test_verify_serial_mode_lists_skips() -> None:
    text = (REPO / "verify.sh").read_text(encoding="utf-8")
    assert '"${PYTEST[@]}" -q -rs "$@"' in text


def test_find_test_files_skips_hidden_dirs_only_below_the_search_root(tp, tmp_path, monkeypatch):
    """A checkout under a hidden directory (a `.claude/worktrees/...` worktree) still finds
    its tests; a hidden directory inside the tree is still skipped."""
    repo = tmp_path / ".hidden-parent" / "repo"
    (repo / "tests" / "e2e").mkdir(parents=True)
    (repo / "tests" / ".cache").mkdir()
    for rel in ("tests/test_a.py", "tests/e2e/test_b.py", "tests/.cache/test_c.py"):
        (repo / rel).write_text("")
    monkeypatch.setattr(tp, "REPO", repo.resolve())
    assert tp.find_test_files([str(repo / "tests")]) == ["tests/e2e/test_b.py", "tests/test_a.py"]


def test_reading_a_crates_file_that_is_not_listed_is_refused() -> None:
    """The list is what lets CI skip this suite (tests/conftest.py)."""
    (REPO / "crates" / "orch" / "src" / "workers.rs").read_text(encoding="utf-8")
    with pytest.raises(RuntimeError, match="python-suite-crates-inputs"):
        (REPO / "crates" / "orch" / "Cargo.toml").read_text(encoding="utf-8")
    with pytest.raises(RuntimeError, match="python-suite-crates-inputs"):
        list((REPO / "crates").iterdir())
