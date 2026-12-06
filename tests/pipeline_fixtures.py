"""Shared fixtures for tests/test_pipeline.py and tests/test_acceptance.py.

A tiny Python repo written straight into a bare canonical repository with
plumbing (no work tree): ``calc.py`` with ``add``, its tests, and a
``pytest.ini`` that puts the repo root on ``sys.path``. The test card writes
``tests/acceptance/test_mul.py``; the build card adds ``mul`` to ``calc.py``.
"""

from __future__ import annotations

from pathlib import Path

from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import FILE_MODE, Canonical, Git, TreeEntry
from orch.model import Acceptance, CardKind, CardSpec, DoneCriterion, Expect

ACC_PATHS = ("tests/acceptance/**",)
TEST_IDS = ("test_mul", "test_mul_zero")
E2E_PATHS = ("tests/e2e/**",)
E2E_IDS = ("test_flow",)
GOAL_ACC_PATHS = ACC_PATHS + E2E_PATHS
GOAL_TEST_IDS = TEST_IDS + E2E_IDS

BASE: dict[str, bytes] = {
    "README.md": b"demo\n",
    "pytest.ini": b"[pytest]\npythonpath = .\n",
    "calc.py": b"def add(a, b):\n    return a + b\n",
    "tests/test_calc.py": (
        b"from calc import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\n"
        b"def test_add_zero():\n    assert add(0, 0) == 0\n"
    ),
}

#: Red on the base: the import is inside the test body, so it collects and fails.
RED_TEST = (
    b"def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n\n\n"
    b"def test_mul_zero():\n    from calc import mul\n\n    assert mul(5, 0) == 0\n"
)
#: Passes before any implementation exists.
VACUOUS_TEST = b"def test_mul():\n    assert 2 * 3 == 6\n\n\ndef test_mul_zero():\n    assert 5 * 0 == 0\n"
#: Top-level import of a name that does not exist yet: a collection error.
UNCOLLECTABLE_TEST = (
    b"from calc import mul\n\n\ndef test_mul():\n    assert mul(2, 3) == 6\n\n\n"
    b"def test_mul_zero():\n    assert mul(5, 0) == 0\n"
)
CALC_WITH_MUL = b"def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n"
CALC_BROKEN_ADD = b"def add(a, b):\n    return a - b\n\n\ndef mul(a, b):\n    return a * b\n"
E2E_TEST = b"def test_flow():\n    from calc import add\n\n    assert add(2, 2) == 4\n"

CRIT = DoneCriterion(runner="pytest", argv=("pytest", "tests/acceptance", "-q"), expect=Expect(tests_min=2))
E2E_CRIT = DoneCriterion(runner="pytest", argv=("pytest", "tests/e2e", "-q"), expect=Expect(tests_min=1))
FULL = DoneCriterion(runner="pytest", argv=("pytest", "-q"))

TEST_CARD = CardSpec(
    slug="T1", kind=CardKind.TEST, title="mul tests", instructions="write tests", owns_paths=ACC_PATHS,
    done_criteria=(CRIT,),
)  # fmt: skip
BUILD_CARD = CardSpec(
    slug="B1",
    kind=CardKind.BUILD,
    title="mul",
    instructions="add mul",
    owns_paths=("calc.py",),
    acceptance=Acceptance(card="C00001", paths=ACC_PATHS, test_ids=TEST_IDS),
    done_criteria=(CRIT,),
)
E2E_CARD = CardSpec(
    slug="E2E",
    kind=CardKind.TEST,
    title="flow",
    instructions="end to end",
    owns_paths=E2E_PATHS,
    acceptance=Acceptance(card="E2E", paths=E2E_PATHS, test_ids=E2E_IDS),
    done_criteria=(E2E_CRIT,),
    end_to_end=True,
)
CHORE_CARD = CardSpec(
    slug="CH1", kind=CardKind.CHORE, title="readme", instructions="docs", owns_paths=("README.md", "docs/**"),
)  # fmt: skip


def make_canonical(tmp_path: Path) -> Canonical:
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    git = Git(cfg)
    path = tmp_path / "canon.git"
    git.run(["init", "-q", "--bare", "--template=", "--initial-branch=main", str(path)])
    return Canonical(git, path)


def blob(repo: Canonical, data: bytes) -> str:
    return repo.run(["hash-object", "-w", "--stdin"], input=data).stdout.decode().strip()


def mktree(
    repo: Canonical, files: dict[str, bytes | tuple[str, bytes] | None], base: str | None = None
) -> str:
    """``base`` (or an empty tree) with paths set (bytes, or (mode, bytes)) or removed (None)."""
    entries = dict(repo.ls_tree(base)) if base else {}
    for path, val in files.items():
        if val is None:
            entries.pop(path, None)
            continue
        mode, data = val if isinstance(val, tuple) else (FILE_MODE, val)
        entries[path] = TreeEntry(mode, "blob", blob(repo, data))
    return repo.write_tree(entries)


def commit(repo: Canonical, tree: str, parent: str | None = None) -> str:
    return repo.commit_tree(tree, [parent] if parent else [], "fixture", date="1700000000 +0000")


def content(repo: Canonical, tree: str, path: str) -> bytes:
    return repo.run(["cat-file", "blob", repo.ls_tree(tree)[path].oid]).stdout
