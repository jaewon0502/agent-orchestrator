"""orch.sizing: size recomputed from the real diff (DESIGN §8.3, §9.3, §16.7). Pure functions."""

from __future__ import annotations

import pytest

from orch.gitops import NumStat
from orch.model import Size
from orch.sizing import (
    DEFAULT_THRESHOLDS,
    SizeThresholds,
    actual_size,
    effective_size,
    is_dependency_manifest,
    pyproject_dependency_change,
    raise_note_ko,
    sensitive_class,
)


def ns(path: str, added: int | None = 1, deleted: int | None = 0) -> NumStat:
    return NumStat(path=path, added=added, deleted=deleted)


# --------------------------------------------------------------------------- files and lines


def test_one_small_edit_is_trivial() -> None:
    a = actual_size([ns("src/search/rank.py", 4, 2)])
    assert a.size is Size.TRIVIAL
    assert not a.sensitive
    assert a.reasons_ko == ()
    assert (a.files, a.lines) == (1, 6)


def test_size_by_files_and_lines_takes_the_larger() -> None:
    assert actual_size([ns("src/a.py", 40, 0), ns("src/b.py", 30, 0)]).size is Size.SMALL
    assert actual_size([ns("src/a.py", 300, 50)]).size is Size.STANDARD  # one file, many lines
    many = [ns(f"src/m{i}.py") for i in range(DEFAULT_THRESHOLDS.standard_files + 1)]
    a = actual_size(many)
    assert a.size is Size.LARGE
    assert any("변경 파일 11개" in r for r in a.reasons_ko)
    assert actual_size([ns("src/a.py", 401, 0)]).size is Size.LARGE


def test_threshold_edges_are_inclusive() -> None:
    t = DEFAULT_THRESHOLDS
    assert actual_size([ns("src/a.py", t.trivial_lines, 0)]).size is Size.TRIVIAL
    assert actual_size([ns("src/a.py", t.trivial_lines + 1, 0)]).size is Size.SMALL


def test_extra_paths_are_merged_with_numstat() -> None:
    a = actual_size([ns("src/a.py")], ["src/a.py", "src/b.py", "src/c.py"])
    assert a.files == 3
    assert a.size is Size.SMALL


def test_custom_thresholds() -> None:
    tight = SizeThresholds(trivial_files=0, trivial_lines=0, small_files=1, small_lines=1)
    assert actual_size([ns("src/a.py", 1, 0)], thresholds=tight).size is Size.SMALL


def test_binary_file_is_at_least_standard() -> None:
    a = actual_size([ns("assets/logo.png", None, None)])
    assert a.size is Size.STANDARD
    assert a.binary_files == ("assets/logo.png",)
    assert any("바이너리" in r for r in a.reasons_ko)


def test_public_api_heuristic_is_at_least_standard() -> None:
    a = actual_size([ns("src/pkg/__init__.py", 2, 0)])
    assert a.size is Size.STANDARD
    assert a.public_api_paths == ("src/pkg/__init__.py",)
    assert not a.sensitive


# --------------------------------------------------------------------------- dependencies


@pytest.mark.parametrize(
    "path",
    [
        "package.json",
        "web/package-lock.json",
        "yarn.lock",
        "go.mod",
        "go.sum",
        "Cargo.toml",
        "crates/x/Cargo.lock",
        "uv.lock",
        "poetry.lock",
        "requirements.txt",
        "requirements-dev.txt",
        "requirements/base.txt",
        "Gemfile.lock",
    ],
)
def test_dependency_manifests_make_it_large(path: str) -> None:
    assert is_dependency_manifest(path)
    a = actual_size([ns(path, 1, 1)])
    assert a.size is Size.LARGE
    assert a.dependency_paths == (path,)
    assert any("의존성 변경" in r for r in a.reasons_ko)


def test_ordinary_json_is_not_a_manifest() -> None:
    assert not is_dependency_manifest("src/data/packages.json")
    assert not is_dependency_manifest("docs/requirements.md")


PYPROJECT_OLD = """
[project]
name = "x"
version = "1.0"
dependencies = ["requests>=2"]

[tool.ruff]
line-length = 100
"""


def test_pyproject_only_dependency_tables_count() -> None:
    ruff_only = PYPROJECT_OLD.replace("line-length = 100", "line-length = 110")
    version_only = PYPROJECT_OLD.replace('version = "1.0"', 'version = "1.1"')
    new_dep = PYPROJECT_OLD.replace('["requests>=2"]', '["requests>=2", "leftpad"]')
    assert not pyproject_dependency_change(PYPROJECT_OLD, ruff_only)
    assert not pyproject_dependency_change(PYPROJECT_OLD, version_only)
    assert pyproject_dependency_change(PYPROJECT_OLD, new_dep)
    assert pyproject_dependency_change(PYPROJECT_OLD, "not toml [")  # unparsable: strict
    assert pyproject_dependency_change(None, PYPROJECT_OLD)  # new file with dependencies
    assert not pyproject_dependency_change(PYPROJECT_OLD.encode(), PYPROJECT_OLD.encode())

    a = actual_size(
        [ns("pyproject.toml", 1, 1)], pyproject_texts={"pyproject.toml": (PYPROJECT_OLD, ruff_only)}
    )
    assert a.size is Size.TRIVIAL
    assert a.dependency_paths == ()
    b = actual_size(
        [ns("pyproject.toml", 1, 0)], pyproject_texts={"pyproject.toml": (PYPROJECT_OLD, new_dep)}
    )
    assert b.size is Size.LARGE
    assert b.dependency_paths == ("pyproject.toml",)


def test_pyproject_without_texts_takes_the_strict_side() -> None:
    a = actual_size([ns("pyproject.toml", 1, 1)])
    assert a.size is Size.LARGE
    assert a.dependency_paths == ("pyproject.toml",)
    assert a.sensitive  # its test tables may have moved (§9.3)


def test_pyproject_test_table_change_is_protected() -> None:
    new = PYPROJECT_OLD + '\n[tool.pytest.ini_options]\naddopts = "-p no:cacheprovider"\n'
    a = actual_size([ns("pyproject.toml", 2, 0)], pyproject_texts={"pyproject.toml": (PYPROJECT_OLD, new)})
    assert a.sensitive
    assert "pyproject.toml" in a.sensitive_paths
    assert a.dependency_paths == ()


# --------------------------------------------------------------------------- sensitive paths


@pytest.mark.parametrize(
    ("path", "cls"),
    [
        ("src/auth/login.py", "auth"),
        ("src/AuthService.ts", "auth"),
        ("app/oauth_callback.py", "auth"),
        ("lib/authentication.rb", "auth"),
        ("services/billing/invoice.go", "billing"),
        ("src/payments/refund.py", "billing"),
        ("src/PaymentController.java", "billing"),
        ("db/migrations/0001_init.sql", "migration"),
        ("alembic/versions/abc.py", "migration"),
        (".env", "env_file"),
        ("deploy/.env.production", "env_file"),
        ("config/prod.env", "env_file"),
        (".github/workflows/ci.yml", "ci"),
        (".github/CODEOWNERS", "ci"),
        (".gitlab-ci.yml", "ci"),
    ],
)
def test_sensitive_classes(path: str, cls: str) -> None:
    assert sensitive_class(path) == cls
    a = actual_size([ns(path)])
    assert a.size is Size.LARGE
    assert a.sensitive
    assert path in a.sensitive_paths
    assert any("민감 경로" in r for r in a.reasons_ko)


@pytest.mark.parametrize(
    "path", ["src/authors.py", "docs/author_guide.md", "src/search/rank.py", "src/environ.py"]
)
def test_look_alikes_are_not_sensitive(path: str) -> None:
    assert sensitive_class(path) is None
    assert not actual_size([ns(path)]).sensitive


def test_protected_files_are_sensitive() -> None:
    a = actual_size([ns("tests/conftest.py"), ns("CLAUDE.md")])
    assert a.size is Size.LARGE
    assert a.sensitive
    assert "보호 파일" in a.sensitive_paths["tests/conftest.py"]
    assert "에이전트 설정" in a.sensitive_paths["CLAUDE.md"]


def test_acceptance_paths_are_protected() -> None:
    a = actual_size([ns("tests/acceptance/search/test_rank.py")], acceptance_paths=["tests/acceptance/**"])
    assert a.sensitive
    assert "수락 테스트" in a.sensitive_paths["tests/acceptance/search/test_rank.py"]
    assert not actual_size([ns("tests/acceptance/search/test_rank.py")]).sensitive


def test_reason_names_at_most_three_paths() -> None:
    a = actual_size([ns(f"src/auth/m{i}.py") for i in range(5)])
    reason = next(r for r in a.reasons_ko if r.startswith("민감 경로"))
    assert "외 2개" in reason


# --------------------------------------------------------------------------- effective size


def test_effective_size_is_the_max() -> None:
    small = actual_size([ns("src/a.py", 40, 0), ns("src/b.py", 30, 0)])
    assert effective_size(Size.TRIVIAL, small) is Size.SMALL
    assert effective_size(Size.LARGE, small) is Size.LARGE
    assert effective_size(Size.SMALL, Size.STANDARD) is Size.STANDARD


def test_untrusted_inputs_raise_to_standard() -> None:
    trivial = actual_size([ns("src/a.py")])
    assert effective_size(Size.TRIVIAL, trivial) is Size.TRIVIAL
    assert effective_size(Size.TRIVIAL, trivial, untrusted_inputs=True) is Size.STANDARD
    assert effective_size(Size.LARGE, trivial, untrusted_inputs=True) is Size.LARGE


def test_raise_note_only_when_raised() -> None:
    trivial = actual_size([ns("src/a.py")])
    assert raise_note_ko(Size.SMALL, trivial) is None
    sensitive = actual_size([ns("src/auth/login.py")])
    note = raise_note_ko(Size.SMALL, sensitive)
    assert note is not None
    assert "small → large" in note
    assert "민감 경로" in note
    untrusted = raise_note_ko(Size.TRIVIAL, trivial, untrusted_inputs=True)
    assert untrusted is not None and "trivial → standard" in untrusted and "오염" in untrusted
