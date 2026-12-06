"""Review round 3, collector cluster (DESIGN §7.1 R1, §7.2, §7.3, §8.1).

T0/T5 a worker that runs the tests in its work tree leaves Python bytecode;
it must not reach the result tree and strike an honest attempt. Workers get
PYTHONDONTWRITEBYTECODE=1, and collection leaves untracked ``__pycache__``
bytecode out. A .pyc tracked in the start tree, or one outside
``__pycache__``, is still collected and still fails nonexec.
T13 the read cap counts only new or changed content, not the start tree.
T18 the temporary index dir a killed process left is swept by the next use.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
from pathlib import Path

import pytest

import orch
from orch import gitops, pipeline
from orch.envbuild import base_worker_env, finalize
from orch.gitops import Canonical, WorkTreeRefused
from pipeline_fixtures import ACC_PATHS, BASE, BUILD_CARD, CALC_WITH_MUL, RED_TEST, make_canonical, mktree

KIB = 1024
MIB = 1024 * KIB
TAG = sys.implementation.cache_tag


def _bytecode_env() -> dict[str, str]:
    """This test run's env with bytecode writing on, as a worker's would be by default."""
    return {
        k: v for k, v in os.environ.items() if k not in ("PYTHONDONTWRITEBYTECODE", "PYTHONPYCACHEPREFIX")
    }


def _start(tmp_path: Path, extra: dict[str, bytes] | None = None) -> tuple[Canonical, str, Path]:
    (tmp_path / "canon").mkdir()
    repo = make_canonical(tmp_path / "canon")
    start = mktree(repo, {**BASE, "tests/acceptance/test_mul.py": RED_TEST, **(extra or {})})
    wt = tmp_path / "wt"
    repo.materialize(start, wt)
    return repo, start, wt


def _run_python_like_pytest(wt: Path) -> None:
    """Write the bytecode a test run writes: imported modules and compiled tests."""
    env = _bytecode_env()
    subprocess.run([sys.executable, "-c", "import calc"], cwd=wt, env=env, check=True)
    subprocess.run([sys.executable, "-m", "compileall", "-q", "tests"], cwd=wt, env=env, check=True)
    assert (wt / "__pycache__" / f"calc.{TAG}.pyc").is_file()
    assert (wt / "tests" / "acceptance" / "__pycache__" / f"test_mul.{TAG}.pyc").is_file()


def _nonexec(repo: Canonical, start: str, result: str) -> pipeline.NonExecResult:
    return pipeline.nonexec_stage(
        repo, card=BUILD_CARD, from_tree=start, to_tree=result, acceptance_paths=ACC_PATHS
    )


# --------------------------------------------------------------------------- T0 / T5


def test_worker_env_turns_bytecode_writing_off(tmp_path: Path) -> None:
    env = finalize(
        base_worker_env(
            source_env={"PATH": os.environ.get("PATH", ""), "PYTHONDONTWRITEBYTECODE": ""},
            home=tmp_path / "h",
            tmpdir=tmp_path / "t",
            git_config_global=tmp_path / "g",
        )
    )
    assert env["PYTHONDONTWRITEBYTECODE"] == "1"
    (tmp_path / "h").mkdir()
    (tmp_path / "t").mkdir()
    (tmp_path / "calc.py").write_bytes(b"X = 1\n")
    subprocess.run([sys.executable, "-c", "import calc"], cwd=tmp_path, env=env, check=True)
    assert not (tmp_path / "__pycache__").exists()


def test_honest_worker_that_ran_the_tests_passes_nonexec(tmp_path: Path) -> None:
    repo, start, wt = _start(tmp_path)
    (wt / "calc.py").write_bytes(CALC_WITH_MUL)
    _run_python_like_pytest(wt)
    # pytest's own name for a rewritten test module, and an optimized import.
    (wt / "tests" / "__pycache__" / f"test_calc.{TAG}-pytest-9.2.0.pyc").write_bytes(b"\0")
    (wt / "__pycache__" / f"calc.{TAG}.opt-1.pyc").write_bytes(b"\0")
    result = repo.collect_tree(wt, base_tree=start)
    assert [c.path for c in repo.changes(start, result)] == ["calc.py"]
    ne = _nonexec(repo, start, result)
    assert ne.ok, [(f.code, f.path) for f in ne.failures]


def test_untracked_bytecode_stays_out_whatever_gitignore_says(tmp_path: Path) -> None:
    repo, start, wt = _start(tmp_path)
    (wt / ".gitignore").write_bytes(b"!__pycache__/\n!*.pyc\n!*.pyo\n")
    (wt / "pkg" / "__pycache__").mkdir(parents=True)
    (wt / "pkg" / "__pycache__" / ".gitignore").write_bytes(b"!*\n")
    for name in (f"calc.{TAG}.pyc", "old.pyo"):
        (wt / "pkg" / "__pycache__" / name).write_bytes(b"\0planted")
    result = repo.collect_tree(wt, base_tree=start)
    paths = set(repo.ls_tree(result))
    assert not {p for p in paths if p.endswith((".pyc", ".pyo"))}
    assert ".gitignore" in paths and "pkg/__pycache__/.gitignore" in paths  # only bytecode is left out


def test_planted_bytecode_outside_pycache_or_tracked_is_still_caught(tmp_path: Path) -> None:
    tracked_pyc = f"__pycache__/calc.{TAG}.pyc"
    repo, start, wt = _start(tmp_path, {tracked_pyc: b"\0start"})
    (wt / "calc.py").write_bytes(CALC_WITH_MUL)
    (wt / tracked_pyc).write_bytes(b"\0planted")  # tracked in the start tree: changed
    (wt / "calc.pyc").write_bytes(b"\0planted")  # untracked, outside __pycache__
    (wt / "sub").mkdir()
    (wt / "sub" / "mod.pyo").write_bytes(b"\0planted")
    result = repo.collect_tree(wt, base_tree=start)
    changed = {c.path for c in repo.changes(start, result)}
    assert {tracked_pyc, "calc.pyc", "sub/mod.pyo"} <= changed
    ne = _nonexec(repo, start, result)
    assert not ne.ok
    hijacked = {f.path for f in ne.failures if f.code == "import_hijack"}
    assert {tracked_pyc, "calc.pyc", "sub/mod.pyo"} <= hijacked


def test_deleting_a_tracked_pyc_is_still_collected(tmp_path: Path) -> None:
    tracked_pyc = f"pkg/__pycache__/m.{TAG}.pyc"
    repo, start, wt = _start(tmp_path, {tracked_pyc: b"\0start"})
    (wt / tracked_pyc).unlink()
    result = repo.collect_tree(wt, base_tree=start)
    assert tracked_pyc not in repo.ls_tree(result)


# --------------------------------------------------------------------------- T13


def _big_repo(tmp_path: Path) -> tuple[Canonical, str, Path]:
    big = {f"assets/a{i}.bin": os.urandom(MIB) for i in range(4)}
    return _start(tmp_path, big)


def test_read_cap_does_not_count_unchanged_start_tree_files(tmp_path: Path) -> None:
    repo, start, wt = _big_repo(tmp_path)  # 4 MiB tracked
    (wt / "calc.py").write_bytes(CALC_WITH_MUL)
    result = repo.collect_tree(wt, base_tree=start, max_read_bytes=3 * MIB)
    assert [c.path for c in repo.changes(start, result)] == ["calc.py"]


@pytest.mark.parametrize("how", ["changed", "copied", "sparse"])
def test_read_cap_still_counts_what_the_worker_wrote(tmp_path: Path, how: str) -> None:
    repo, start, wt = _big_repo(tmp_path)
    for i in range(4):
        if how == "changed":
            (wt / "assets" / f"a{i}.bin").write_bytes(os.urandom(MIB))
        elif how == "copied":  # stored content at new paths: max_new_bytes does not see it
            (wt / f"copy{i}.bin").write_bytes((wt / "assets" / "a0.bin").read_bytes())
        else:
            with open(wt / f"sparse{i}.bin", "wb") as f:
                f.truncate(MIB)
    with pytest.raises(WorkTreeRefused, match="over"):
        repo.collect_tree(wt, base_tree=start, max_read_bytes=3 * MIB)


# --------------------------------------------------------------------------- T18

_CHILD = """
import os, signal, sys
from pathlib import Path
from orch.gitops import Canonical, Git
repo = Canonical(Git(Path(sys.argv[1])), sys.argv[2])
with repo._temp_index() as index:
    repo.run(["read-tree", sys.argv[3]], index_file=index)
    print(os.getpid(), flush=True)
    os.kill(os.getpid(), signal.SIGKILL)
"""


def _idx_dirs(parent: Path) -> list[str]:
    return sorted(p.name for p in parent.iterdir() if p.name.startswith("orch-idx-"))


def _killed_mid_collection(repo: Canonical, start: str, tmp_path: Path) -> int:
    env = dict(os.environ)
    src = str(Path(orch.__file__).resolve().parents[1])
    env["PYTHONPATH"] = os.pathsep.join(p for p in (src, env.get("PYTHONPATH")) if p)
    cfg = tmp_path / "canon" / "gitconfig"
    proc = subprocess.run(
        [sys.executable, "-c", _CHILD, str(cfg), str(repo.path), start],
        env=env,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == -signal.SIGKILL, proc.stderr
    return int(proc.stdout.split()[0])


def test_temp_index_left_by_a_killed_process_is_swept(tmp_path: Path) -> None:
    repo, start, wt = _start(tmp_path)
    parent = repo.path.parent
    _killed_mid_collection(repo, start, tmp_path)
    left = _idx_dirs(parent)
    assert len(left) == 1 and (parent / left[0] / "index").is_file()

    repo.collect_tree(wt, base_tree=start)  # the next collection
    assert _idx_dirs(parent) == []


def test_sweep_keeps_dirs_of_running_processes(tmp_path: Path) -> None:
    repo, start, wt = _start(tmp_path)
    parent = repo.path.parent
    prefix = gitops.TEMP_INDEX_PREFIX
    live_other = parent / f"{prefix}{os.getppid()}-0badc0de-x1"  # a running process
    same_pid_old = parent / f"{prefix}{os.getpid()}-{'0' * 8}-x2"  # this pid, an earlier process
    if gitops._PROCESS_TOKEN == "0" * 8:
        pytest.skip("token collision")
    target = tmp_path / "elsewhere"
    target.mkdir()
    (target / "keep").write_bytes(b"x")
    dead = _killed_mid_collection(repo, start, tmp_path)
    link = parent / f"{prefix}{dead}-0badc0de-x3"  # a symlink is never followed
    for d in (live_other, same_pid_old):
        d.mkdir()
        (d / "index").write_bytes(b"x")
    link.symlink_to(target)

    with repo._temp_index() as own:  # sweeps first; a sweep meanwhile keeps this one
        own.write_bytes(b"in use")
        gitops._sweep_temp_indexes(parent)
        assert own.is_file()
    assert live_other.is_dir()
    assert not same_pid_old.exists()
    assert (target / "keep").is_file()
    assert sorted(_idx_dirs(parent)) == sorted([live_other.name, link.name])
