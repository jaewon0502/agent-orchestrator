"""orch.checks.nonexec: §8.1 item 1 (paths, symlinks, protected and import-hijack files)."""

from __future__ import annotations

import pytest

from orch.checks import is_test_file
from orch.checks.nonexec import PathChange, check, check_card, clean_path_problem
from orch.model import Acceptance, CardKind, CardSpec

OWNS = ("src/search/**", "tests/unit/search/**")
ACC = ("tests/acceptance/search/**", "tests/e2e/**")


def add(path: str, mode: str = "100644", target: str | None = None) -> PathChange:
    return PathChange(path=path, status="A", new_mode=mode, old_mode=None, symlink_target=target)


def mod(path: str) -> PathChange:
    return PathChange(path=path, status="M", new_mode="100644", old_mode="100644")


def rm(path: str, mode: str = "100644") -> PathChange:
    return PathChange(path=path, status="D", new_mode=None, old_mode=mode)


def run(changes: list[PathChange], kind: CardKind = CardKind.BUILD, owns=OWNS, **kw) -> list[tuple[str, str]]:
    return [
        (f.code, f.path or "") for f in check(changes, kind=kind, owns_paths=owns, acceptance_paths=ACC, **kw)
    ]


def codes(changes: list[PathChange], kind: CardKind = CardKind.BUILD, owns=OWNS, **kw) -> set[str]:
    return {c for c, _ in run(changes, kind, owns, **kw)}


def test_clean_build_passes() -> None:
    changes = [mod("src/search/rank.py"), add("src/search/new.py")]
    assert run(changes) == []


def test_deletion_inside_owns_passes() -> None:
    assert run([rm("src/search/old.py")]) == []


def test_outside_owns() -> None:
    assert run([mod("src/billing/pay.py")]) == [("outside_owns", "src/billing/pay.py")]


def test_deletion_outside_owns_counts() -> None:
    assert codes([rm("src/billing/pay.py")]) == {"outside_owns"}


def test_owns_match_is_case_exact() -> None:
    assert codes([mod("Src/Search/rank.py")]) == {"outside_owns"}


@pytest.mark.parametrize(
    "path",
    [
        "/etc/passwd",
        "~/x",
        "src/../etc/x",
        "src/./x",
        "src//x",
        "",
        ".git/config",
        "src/.GIT/hooks/pre-commit",
    ],
)
def test_bad_paths(path: str) -> None:
    assert codes([mod(path)], owns=("**",)) == {"bad_path"}
    assert clean_path_problem(path)


def test_bad_status() -> None:
    assert codes([PathChange(path="src/search/a.py", status="R")]) == {"bad_status"}


# ---------------------------------------------------------------------------
# Protected files


@pytest.mark.parametrize(
    ("path", "code"),
    [
        ("CLAUDE.md", "protected"),
        (".claude/settings.json", "protected"),
        (".github/workflows/ci.yml", "protected"),
        ("docs/contracts/search.json", "protected"),
        ("docs/decisions/0002-retry.md", "protected"),
        ("src/__snapshots__/a.snap", "protected"),
        (".gitattributes", "protected"),
        ("pytest.ini", "protected"),
        ("conftest.py", "import_hijack"),
        ("src/search/conftest.py", "import_hijack"),
        ("src/sitecustomize.py", "import_hijack"),
        ("evil.pth", "import_hijack"),
        ("src/search/__pycache__/rank.cpython-312.pyc", "import_hijack"),
        ("src/search/routes.toml", "control_file"),
        ("policy.toml", "control_file"),
    ],
)
def test_protected_for_build(path: str, code: str) -> None:
    assert code in codes([mod(path)], owns=("**",))


@pytest.mark.parametrize(
    "path",
    [
        "CLAUDE.md",
        ".github/workflows/ci.yml",
        "conftest.py",
        "tests/acceptance/search/conftest.py",
        "x.pyc",
        "docs/decisions/0002-retry.md",
    ],
)
def test_plan_may_change_protected_files(path: str) -> None:
    assert run([mod(path)], kind=CardKind.PLAN, owns=("**",)) == []


@pytest.mark.parametrize("path", ["policy.toml", "control/routes.toml", "docs/commander_prompt.md"])
def test_control_files_fail_even_for_plan(path: str) -> None:
    assert codes([mod(path)], kind=CardKind.PLAN, owns=("**",)) == {"control_file"}


def test_protection_is_case_insensitive() -> None:
    assert "protected" in codes([add(".Claude/settings.json")], owns=("**",))
    assert "import_hijack" in codes([add("src/search/ConfTest.py")], owns=("**",))


def test_test_card_conftest_is_refused() -> None:
    # A test card owns its acceptance paths, but conftest goes through plan only (§9.3).
    changes = [add("tests/acceptance/search/conftest.py")]
    assert codes(changes, kind=CardKind.TEST, owns=("tests/acceptance/search/**",)) == {"import_hijack"}


def test_chore_cannot_change_protected() -> None:
    assert codes([mod("tox.ini")], kind=CardKind.CHORE, owns=("**",)) == {"protected"}


# ---------------------------------------------------------------------------
# pyproject.toml

PY = '[project]\nname = "x"\n\n[tool.pytest.ini_options]\naddopts = "-q"\n'


def test_pyproject_test_table_change_fails() -> None:
    texts = {"pyproject.toml": (PY, PY.replace("-q", "-q -p evil"))}
    assert codes([mod("pyproject.toml")], owns=("**",), pyproject_texts=texts) == {"pyproject_test_config"}


def test_pyproject_other_change_passes() -> None:
    texts = {"pyproject.toml": (PY, PY.replace('name = "x"', 'name = "y"'))}
    assert run([mod("pyproject.toml")], owns=("**",), pyproject_texts=texts) == []


def test_pyproject_without_contents_fails_strict() -> None:
    assert codes([mod("pyproject.toml")], owns=("**",)) == {"pyproject_test_config"}


def test_pyproject_plan_passes() -> None:
    texts = {"pyproject.toml": (PY, PY.replace("-q", "-x"))}
    assert run([mod("pyproject.toml")], kind=CardKind.PLAN, owns=("**",), pyproject_texts=texts) == []


def test_nested_pyproject_checked_too() -> None:
    texts = {"pkg/pyproject.toml": (None, PY)}
    assert codes([add("pkg/pyproject.toml")], owns=("**",), pyproject_texts=texts) == {
        "pyproject_test_config"
    }


# ---------------------------------------------------------------------------
# Acceptance paths and existing tests (§3.1)


@pytest.mark.parametrize(
    "change",
    [
        mod("tests/acceptance/search/test_rank.py"),
        rm("tests/acceptance/search/test_rank.py"),
        add("tests/acceptance/search/test_extra.py"),
        mod("tests/e2e/test_flow.py"),
    ],
)
def test_build_may_not_touch_acceptance_paths(change: PathChange) -> None:
    assert codes([change], owns=("**",)) == {"acceptance_modified"}


def test_acceptance_rule_skipped_off_the_build_diff() -> None:
    # Candidate diff vs base carries the pinned overlay; its files are hash-checked (§8.1 item 3).
    assert run([add("tests/acceptance/search/test_rank.py")], owns=("**",), build_diff=False) == []


def test_test_card_writes_its_acceptance_paths() -> None:
    changes = [add("tests/acceptance/search/test_rank.py"), mod("tests/acceptance/search/helpers.py")]
    assert run(changes, kind=CardKind.TEST, owns=("tests/acceptance/search/**",)) == []


def test_test_card_outside_its_owns() -> None:
    changes = [add("tests/e2e/test_x.py")]
    assert codes(changes, kind=CardKind.TEST, owns=("tests/acceptance/search/**",)) == {"outside_owns"}


def test_chore_may_not_touch_acceptance_paths_even_off_build_diff() -> None:
    changes = [add("tests/acceptance/search/fixture.py")]
    assert codes(changes, kind=CardKind.CHORE, owns=("**",), build_diff=False) == {"acceptance_modified"}


@pytest.mark.parametrize(
    "path",
    [
        "tests/unit/search/test_rank.py",
        "src/search/rank_test.py",
        "web/src/search.test.ts",
        "web/src/__tests__/search.ts",
        "pkg/search/rank_test.go",
        "pkg/search/testdata/input.json",
        "crate/tests/search.rs",
    ],
)
def test_build_may_not_add_modify_or_delete_tests(path: str) -> None:
    # Review 2 (S3): a build card's own test file could neither run in its check nor merge unrun.
    assert is_test_file(path)
    assert codes([add(path)], owns=("**",)) == {"test_added"}
    assert codes([mod(path)], owns=("**",)) == {"test_modified"}
    assert codes([rm(path)], owns=("**",)) == {"test_modified"}
    assert run([add(path)], kind=CardKind.CHORE, owns=("**",)) == []


def test_other_kinds_may_modify_tests() -> None:
    assert run([mod("tests/unit/test_a.py")], kind=CardKind.CHORE, owns=("**",)) == []


def test_type_change_of_test_counts_as_modification() -> None:
    change = PathChange(path="tests/unit/test_a.py", status="T", new_mode="100755", old_mode="100644")
    assert codes([change], owns=("**",)) == {"test_modified"}


# ---------------------------------------------------------------------------
# Symlinks and submodules


def test_symlink_refused_by_default() -> None:
    assert codes([add("src/search/link", "120000", "rank.py")]) == {"symlink"}


def test_symlink_inside_owns_allowed_when_card_allows() -> None:
    assert run([add("src/search/link", "120000", "rank.py")], allow_symlinks=True) == []


@pytest.mark.parametrize(
    "target",
    [
        "../../../etc/passwd",  # escapes the repo
        "/etc/passwd",  # absolute
        "~/.ssh/id_rsa",
        "../billing/pay.py",  # inside the repo, outside owns
        "../../CLAUDE.md",  # protected
        "",
    ],
)
def test_allowed_symlink_must_stay_inside_owns(target: str) -> None:
    assert codes([add("src/search/link", "120000", target)], allow_symlinks=True) == {"symlink"}


def test_symlink_chain_through_changed_link() -> None:
    changes = [
        add("src/search/a", "120000", "b"),
        add("src/search/b", "120000", "../../outside"),
    ]
    found = run(changes, allow_symlinks=True)
    assert ("symlink", "src/search/a") in found and ("symlink", "src/search/b") in found


def test_symlink_through_base_directory_link() -> None:
    # src/search/data already links outside on the base; a new link through it escapes too.
    changes = [add("src/search/l", "120000", "data/secret")]
    base = {"src/search/data": "../../../etc"}
    assert codes(changes, allow_symlinks=True, base_symlinks=base) == {"symlink"}
    assert run(changes, allow_symlinks=True) == []  # without knowing the base link it looks fine


def test_symlink_loop_is_refused() -> None:
    changes = [add("src/search/a", "120000", "b"), add("src/search/b", "120000", "a")]
    assert codes(changes, allow_symlinks=True) == {"symlink"}


def test_symlink_type_change_and_deleted_link() -> None:
    change = PathChange(
        path="src/search/x", status="T", new_mode="120000", old_mode="100644", symlink_target="/etc"
    )
    assert codes([change]) == {"symlink"}
    assert run([rm("src/search/oldlink", "120000")]) == []


def test_gitlink_refused() -> None:
    assert codes([add("src/search/vendor", "160000")]) == {"submodule"}


# ---------------------------------------------------------------------------
# check_card


def test_check_card_uses_spec() -> None:
    spec = CardSpec(
        slug="B1",
        kind=CardKind.BUILD,
        title="t",
        instructions="i",
        owns_paths=("src/search/**",),
        acceptance=Acceptance(card="C00001", paths=ACC[:1], test_ids=("t",)),
    )
    found = check_card([mod("src/search/a.py"), mod("README.md")], spec, acceptance_paths=ACC)
    assert [(f.code, f.path) for f in found] == [("outside_owns", "README.md")]
    assert all(f.detail_ko for f in found)
