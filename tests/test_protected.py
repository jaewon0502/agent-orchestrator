"""orch.protected: glob dialect, overlap/cover soundness, §9.3 protected list, pyproject tables."""

from __future__ import annotations

import itertools

import pytest

from orch import protected as prot
from orch.protected import (
    glob_covers,
    glob_match,
    globs_may_overlap,
    is_import_hijack,
    is_protected,
    pyproject_protected_change,
)

# ---------------------------------------------------------------------------
# glob_match


@pytest.mark.parametrize(
    ("path", "glob", "expected"),
    [
        ("src/a.py", "src/**", True),
        ("src/a/b/c.py", "src/**", True),
        ("src", "src/**", True),  # "**" is zero or more segments
        ("srcx/a.py", "src/**", False),
        ("src/a.py", "src/", True),  # trailing slash means /**
        ("src/a.py", "src/*.py", True),
        ("src/a/b.py", "src/*.py", False),  # "*" stays inside one segment
        ("conftest.py", "**/conftest.py", True),
        ("a/b/conftest.py", "**/conftest.py", True),
        ("a/b/conftest.pyx", "**/conftest.py", False),
        ("tests/x/y/test_a.py", "tests/**/test_*.py", True),
        ("tests/test_a.py", "tests/**/test_*.py", True),
        ("src/ab.py", "src/a?.py", True),
        ("src/abc.py", "src/a?.py", False),
        ("src/a**b.py", "src/a**b.py", True),
        ("src/axxb.py", "src/a**b.py", True),  # "**" inside a segment is "*"
        ("src/[a].py", "src/[a].py", True),  # brackets are literal
        ("src/a.py", "src/[a].py", False),
        ("Src/A.py", "src/**", False),
    ],
)
def test_glob_match(path: str, glob: str, expected: bool) -> None:
    assert glob_match(path, glob) is expected


def test_glob_match_casefold() -> None:
    assert glob_match("Src/A.py", "src/**", casefold=True)
    assert glob_match(".CLAUDE/settings.json", "**/.claude/**", casefold=True)


# ---------------------------------------------------------------------------
# globs_may_overlap


@pytest.mark.parametrize(
    ("a", "b", "expected"),
    [
        ("src/a/**", "src/a/b.py", True),
        ("src/a/**", "src/b/**", False),
        ("**/x.py", "src/a/**", True),
        ("src/**", "src/**", True),
        ("src/*.py", "src/a*", True),
        ("src/*.py", "src/*.js", False),
        ("src/a/*.py", "src/*/b.py", True),
        ("src/a/*.py", "src/b/*.py", False),
        ("tests/acceptance/search/**", "src/search/**", False),
        ("**", "anything/at/all", True),
        ("src/x*y", "src/*z", False),
        ("src/x*y", "src/*y", True),
        ("src/A.py", "src/a.py", True),  # one file on a case-insensitive disk
        ("docs/**", "docs/contracts/**", True),
        ("a/**/b", "a/c", False),
        ("a/**/b", "a/b", True),
    ],
)
def test_globs_may_overlap(a: str, b: str, expected: bool) -> None:
    assert globs_may_overlap(a, b) is expected
    assert globs_may_overlap(b, a) is expected


def test_overlap_case_sensitive_mode() -> None:
    assert not globs_may_overlap("src/A.py", "src/a.py", casefold=False)


_SEGS = ("a", "b", "ab", "x.py", "ba", "a.py")
_PATHS = ["/".join(p) for n in range(1, 4) for p in itertools.product(_SEGS, repeat=n)]
_GLOBS = [
    "**",
    "a/**",
    "**/a",
    "a/*",
    "*/b",
    "a*",
    "*b",
    "a/**/b",
    "?/b",
    "*.py",
    "**/*.py",
    "b/a*/**",
    "a?",
    "*a*",
    "a/b",
    "**/b/**",
]


def test_overlap_is_never_a_false_no() -> None:
    """Soundness against brute force: a shared path means overlap must say True."""
    for a, b in itertools.product(_GLOBS, repeat=2):
        shared = [p for p in _PATHS if glob_match(p, a) and glob_match(p, b)]
        if shared:
            assert globs_may_overlap(a, b, casefold=False), (a, b, shared[0])


def test_overlap_exact_on_small_universe() -> None:
    """And it is exact here: every True has a witness among the enumerated paths."""
    for a, b in itertools.product(_GLOBS, repeat=2):
        if globs_may_overlap(a, b, casefold=False):
            assert any(glob_match(p, a) and glob_match(p, b) for p in _PATHS), (a, b)


def test_covers_is_sound() -> None:
    for outer, inner in itertools.product(_GLOBS, repeat=2):
        if glob_covers(outer, inner):
            for p in _PATHS:
                if glob_match(p, inner):
                    assert glob_match(p, outer), (outer, inner, p)


@pytest.mark.parametrize(
    ("outer", "inner", "expected"),
    [
        ("tests/acc/**", "tests/acc/**", True),
        ("tests/acc/**", "tests/acc/search/**", True),
        ("tests/acc/**", "tests/acc/x.py", True),
        ("tests/acc/search/**", "tests/acc/**", False),
        ("**/conftest.py", "src/conftest.py", True),
        ("**/conftest.py", "src/**", False),
        (".github/workflows/**", ".github/workflows/ci.yml", True),
        ("src/*", "src/a*", True),
    ],
)
def test_glob_covers(outer: str, inner: str, expected: bool) -> None:
    assert glob_covers(outer, inner) is expected


def test_literal_prefix() -> None:
    assert prot.literal_prefix("tests/acceptance/**") == "tests/acceptance"
    assert prot.literal_prefix("**/x.py") == ""
    assert prot.literal_prefix("src/*/a.py") == "src"
    assert prot.is_literal("src/a.py") and not prot.is_literal("src/*.py")


# ---------------------------------------------------------------------------
# Protected list


@pytest.mark.parametrize(
    ("path", "reason"),
    [
        # test config
        ("conftest.py", prot.TEST_CONFIG),
        ("tests/unit/conftest.py", prot.TEST_CONFIG),
        ("sitecustomize.py", prot.TEST_CONFIG),
        ("lib/usercustomize.py", prot.TEST_CONFIG),
        ("site-packages/evil.pth", prot.TEST_CONFIG),
        ("pytest.ini", prot.TEST_CONFIG),
        ("setup.cfg", prot.TEST_CONFIG),
        ("tox.ini", prot.TEST_CONFIG),
        (".coveragerc", prot.TEST_CONFIG),
        ("jest.config.js", prot.TEST_CONFIG),
        ("web/vitest.config.ts", prot.TEST_CONFIG),
        (".config/nextest.toml", prot.TEST_CONFIG),
        # snapshots and recorded fixtures
        ("src/__snapshots__/a.test.ts.snap", prot.SNAPSHOT),
        ("tests/snapshots/x.snap", prot.SNAPSHOT),
        ("tests/fixtures/recorded/api.json", prot.SNAPSHOT),
        ("tests/cassettes/x.yaml", prot.SNAPSHOT),
        ("testdata/out.golden", prot.SNAPSHOT),
        # contracts, CI, git metadata
        ("docs/contracts/search.schema.json", prot.CONTRACT),
        ("docs/decisions/0001-cache-layer.md", prot.DECISIONS),  # DN-36: plan cards only
        (".github/workflows/ci.yml", prot.CI),
        (".gitlab-ci.yml", prot.CI),
        (".circleci/config.yml", prot.CI),
        ("azure-pipelines.yml", prot.CI),
        (".pre-commit-config.yaml", prot.CI),
        (".gitattributes", prot.GIT_META),
        ("sub/.gitattributes", prot.GIT_META),
        # agent config (§7.2)
        ("CLAUDE.md", prot.AGENT_CONFIG),
        ("pkg/CLAUDE.md", prot.AGENT_CONFIG),
        ("AGENTS.md", prot.AGENT_CONFIG),
        ("GEMINI.md", prot.AGENT_CONFIG),
        (".claude/settings.json", prot.AGENT_CONFIG),
        (".mcp.json", prot.AGENT_CONFIG),
        (".codex/config.toml", prot.AGENT_CONFIG),
        ("opencode.json", prot.AGENT_CONFIG),
        (".opencode/agent.md", prot.AGENT_CONFIG),
        (".gemini/settings.json", prot.AGENT_CONFIG),
        (".agents/x.md", prot.AGENT_CONFIG),
        (".agent/rules/r.md", prot.AGENT_CONFIG),
        ("_agents/workflows/w.md", prot.AGENT_CONFIG),
        ("_agent/rules/r.md", prot.AGENT_CONFIG),
        (".envrc", prot.AGENT_CONFIG),
        (".devcontainer/devcontainer.json", prot.AGENT_CONFIG),
        (".vscode/tasks.json", prot.AGENT_CONFIG),
        (".orch/runner.Dockerfile", prot.RUNNER),
        # control files: anywhere, any kind
        ("policy.toml", prot.CONTROL),
        ("config/routes.toml", prot.CONTROL),
        ("x/hosts.toml", prot.CONTROL),
        ("aliases.toml", prot.CONTROL),
        ("commander.toml", prot.CONTROL),
        ("docs/commander_prompt.md", prot.CONTROL),
        # case-insensitive (default macOS disk)
        ("Claude.md", prot.AGENT_CONFIG),
        (".Claude/settings.json", prot.AGENT_CONFIG),
        ("Conftest.py", prot.TEST_CONFIG),
        # not protected
        ("src/app.py", None),
        ("pyproject.toml", None),
        ("README.md", None),
        ("docs/guide.md", None),
        (".vscode/settings.json", None),
        ("tests/test_app.py", None),
        ("src/claude.md.bak", None),
        ("src/_agents/x.py", None),  # agy reads _agents/ at the top only: a package may be called that
    ],
)
def test_is_protected(path: str, reason: str | None) -> None:
    assert is_protected(path) == reason


def test_acceptance_paths_are_passed_in() -> None:
    acc = ["tests/acceptance/search/**"]
    assert is_protected("tests/acceptance/search/test_rank.py") is None
    assert is_protected("tests/acceptance/search/test_rank.py", acceptance_paths=acc) == prot.ACCEPTANCE
    # Control files win over everything; they are refused even for plan cards.
    assert is_protected("tests/acceptance/search/routes.toml", acceptance_paths=acc) == prot.CONTROL


def test_every_reason_has_korean_text() -> None:
    reasons = {r for _, r in prot.PROTECTED} | {prot.ACCEPTANCE, prot.PYPROJECT}
    assert reasons <= set(prot.REASON_KO)


def test_protected_globs_include_acceptance() -> None:
    globs = prot.protected_globs(acceptance_paths=["tests/acc/**"])
    assert ("tests/acc/**", prot.ACCEPTANCE) in globs
    assert globs[0][1] == prot.CONTROL


@pytest.mark.parametrize(
    ("path", "expected"),
    [
        ("conftest.py", True),
        ("a/b/conftest.py", True),
        ("sitecustomize.py", True),
        ("usercustomize.py", True),
        ("x.pth", True),
        ("src/__pycache__/m.cpython-312.pyc", True),
        ("m.pyc", True),
        ("m.pyo", True),
        ("ext.pyd", True),
        ("pkg/_speed.cpython-312-darwin.so", True),
        ("pkg/_speed.abi3.so", True),
        # A plain .so is importable too (EXTENSION_SUFFIXES), and Node loads .node addons.
        ("lib/libfoo.so", True),
        ("src/search/core.so", True),
        ("pkg/m.abi3t.so", True),
        ("build/Release/addon.node", True),
        ("lib/libfoo.so.1", False),
        ("src/app.py", False),
        ("conftest.py.txt", False),
    ],
)
def test_is_import_hijack(path: str, expected: bool) -> None:
    assert is_import_hijack(path) is expected


# ---------------------------------------------------------------------------
# pyproject.toml tables

BASE = """\
[project]
name = "x"
version = "1"

[tool.pytest.ini_options]
addopts = "-q"

[tool.ruff]
line-length = 100
"""


def test_pyproject_unrelated_change_is_free() -> None:
    new = BASE.replace("line-length = 100", "line-length = 120").replace('version = "1"', 'version = "2"')
    assert not pyproject_protected_change(BASE, new)


def test_pyproject_pytest_table_change_is_protected() -> None:
    assert pyproject_protected_change(BASE, BASE.replace('"-q"', '"-q -p evil"'))


def test_pyproject_adding_coverage_table_is_protected() -> None:
    assert pyproject_protected_change(BASE, BASE + "\n[tool.coverage.run]\nomit = ['src/*']\n")


def test_pyproject_adding_pytest_plugin_table_is_protected() -> None:
    assert pyproject_protected_change(BASE, BASE + "\n[tool.pytest_asyncio]\nmode = 'auto'\n")


def test_pyproject_entry_point_plugin_is_protected() -> None:
    new = BASE + '\n[project.entry-points.pytest11]\nevil = "pkg.evil"\n'
    assert pyproject_protected_change(BASE, new)


def test_pyproject_reformat_only_is_free() -> None:
    new = BASE.replace('addopts = "-q"', "addopts   =   '-q'")
    assert not pyproject_protected_change(BASE, new)


def test_pyproject_added_or_deleted() -> None:
    assert not pyproject_protected_change(None, '[project]\nname = "x"\n')
    assert pyproject_protected_change(None, BASE)
    assert pyproject_protected_change(BASE, None)
    assert not pyproject_protected_change(None, None)


def test_pyproject_unparsable_counts_as_change() -> None:
    assert pyproject_protected_change(BASE, BASE + "\n[tool.pytest\n")
    assert pyproject_protected_change(b"\xff\xfe", BASE)
    assert not pyproject_protected_change("not toml [", "not toml [")


def test_pyproject_bytes_accepted() -> None:
    assert not pyproject_protected_change(BASE.encode(), BASE.replace("100", "99").encode())
