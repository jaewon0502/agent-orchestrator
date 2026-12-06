"""Deterministic checks (DESIGN §8.1).

Non-executing checks run first and never run repository code:
``orch.checks.nonexec`` (item 1: paths, symlinks, protected files) and
``orch.checks.static`` (item 2: secrets, tripwires, hook bypass). Executing
checks (items 3-4) run in R2 and live in their own modules.

This package module holds what both non-executing checks share: the failure
record and the test-file classification.
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass

from orch.protected import glob_match, globs_may_overlap


@dataclass(frozen=True)
class CheckFailure:
    """One failed rule. ``code`` is stable (callers match on it); ``detail_ko`` is shown as is."""

    code: str
    path: str | None
    detail_ko: str
    line: int | None = None


#: Source code extensions the tripwires read (§8.1 item 2).
CODE_SUFFIXES = {
    ".py": "python",
    ".pyi": "python",
    ".js": "js",
    ".jsx": "js",
    ".mjs": "js",
    ".cjs": "js",
    ".ts": "js",
    ".tsx": "js",
    ".mts": "js",
    ".cts": "js",
    ".go": "go",
    ".rs": "rust",
}

#: Prose files. Hook-bypass words in docs are usually advice, not a bypass.
DOC_SUFFIXES = (".md", ".markdown", ".rst", ".txt", ".adoc")

#: Test files per language (P1a-DEFAULT). Used for two rules: a build card may not add,
#: modify or delete test files (§8.1 item 1, nonexec test_added/test_modified), and
#: tripwires skip test files (§8.1 item 2). Directory names count anywhere in the path.
TEST_FILE_GLOBS: tuple[str, ...] = (
    # Python
    "**/test_*.py",
    "**/*_test.py",
    # JS / TS
    "**/*.test.*",
    "**/*.spec.*",
    "**/__tests__/**",
    # Go
    "**/*_test.go",
    "**/testdata/**",
    # Rust integration tests, and test directories in general
    "**/tests/**",
    "**/test/**",
)


#: P1a-DEFAULT (T2/T4): names a test runner collects by default (pytest ``python_files``,
#: jest/vitest, go test, cargo integration tests). A pinned file under the test card's own
#: ``acceptance.paths`` with such a name is not carried with a build card
#: (``manager.schedule.build_card_pin``): no build card's criteria require it, so the first
#: build to merge would put it on main red (§14). The pytest config is not read there (all
#: three callers must agree without a tree); the test card's red check sees the rest from
#: the run's case ids (``pipeline.placement_problems``).
RUNNER_TEST_NAME_GLOBS = (
    "**/test_*.py",
    "**/*_test.py",
    "**/*.test.*",
    "**/*.spec.*",
    "**/__tests__/**",
    "**/*_test.go",
    "**/tests/*.rs",
)


def runs_as_test(path: str) -> bool:
    """A file a test runner collects by its name alone (``RUNNER_TEST_NAME_GLOBS``).

    P1a-DEFAULT (review round 4, U6): as in ``is_test_file`` (T8), ``*.test.*`` and
    ``*.spec.*`` name tests only for code a runner loads (or a snapshot next to one):
    ``cases.spec.json`` or ``settings.test.json`` beside the acceptance tests is case
    data every build carries, not a test left behind.
    """
    code = language(path) is not None or path.casefold().endswith(_SNAPSHOT_SUFFIX)
    globs = (g for g in RUNNER_TEST_NAME_GLOBS if code or g not in _CODE_ONLY_GLOBS)
    return any(glob_match(path, g, casefold=True) for g in globs)


def language(path: str) -> str | None:
    name = path.rsplit("/", 1)[-1].casefold()
    dot = name.rfind(".")
    return CODE_SUFFIXES.get(name[dot:]) if dot > 0 else None


def is_doc_file(path: str) -> bool:
    return path.casefold().endswith(DOC_SUFFIXES)


#: The JS/TS name patterns name test files only when the file is code a runner loads, or a
#: jest/vitest snapshot next to one (``x.test.ts.snap``). P1a-DEFAULT (review round 3, T8):
#: ``openapi.spec.yaml`` or ``settings.test.json`` are product data, not tests.
_CODE_ONLY_GLOBS = frozenset({"**/*.test.*", "**/*.spec.*"})
_SNAPSHOT_SUFFIX = ".snap"


#: Directory names that make a file a test file by where it is, not by its name.
_TEST_DIR_GLOBS = frozenset({"**/tests/**", "**/test/**"})
_TEST_DIR_NAMES = frozenset({"tests", "test"})


def _holds_a_test_root(path: str, test_roots: Sequence[str]) -> bool:
    """A ``test``/``tests`` directory on ``path`` holds (or lies in) a test root.

    Its other modules are that test tree's helpers and package ``__init__`` files
    (``src/pkg/tests/helpers.py`` beside ``testpaths = src/pkg/tests/unit``), which the
    tests there import: they stay test files (§8.1 item 1, round 2 S3).
    """
    parts = path.split("/")[:-1]
    for i, seg in enumerate(parts):
        if seg.casefold() in _TEST_DIR_NAMES:
            here = "/".join(parts[: i + 1]) + "/**"
            if any(globs_may_overlap(here, r) for r in test_roots):
                return True
    return False


def is_test_file(path: str, *, test_roots: Sequence[str] = ()) -> bool:
    """True for files the language's test runner treats as tests (P1a-DEFAULT patterns).

    ``test_roots``: the directories the repo's pytest config searches, as globs
    (``pipeline.PytestCollect.test_roots``; empty: not known, the whole tree).
    P1a-DEFAULT (review round 3, T8): a Python module that is a test file only by a
    ``test``/``tests`` directory name, lies outside them, and whose ``test``/``tests``
    directories hold none of them is product code (a framework's ``myfw/test/client.py``):
    pytest collects it nowhere, and the repo says where its tests and their helpers live.
    """
    code = language(path) is not None or path.casefold().endswith(_SNAPSHOT_SUFFIX)
    globs = [g for g in TEST_FILE_GLOBS if code or g not in _CODE_ONLY_GLOBS]
    hits = {g for g in globs if glob_match(path, g, casefold=True)}
    if (
        hits
        and test_roots
        and hits <= _TEST_DIR_GLOBS
        and language(path) == "python"
        and not any(glob_match(path, r, casefold=True) for r in test_roots)
        and not _holds_a_test_root(path, test_roots)
    ):
        return False
    return bool(hits)
