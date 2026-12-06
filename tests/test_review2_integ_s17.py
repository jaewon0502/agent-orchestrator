"""Review round 2, integration fixer: S17 (package.json jest/babel keys reach every check)
and the import_hijack message (S1, S2)."""

from __future__ import annotations

import json
from dataclasses import replace

import pytest

from orch import pipeline
from orch.checks import nonexec
from orch.model import CardKind, Size
from orch.sizing import actual_size, pyproject_texts
from pipeline_fixtures import ACC_PATHS, BUILD_CARD, make_canonical, mktree
from test_cards import _plan, base_file, by_slug, run
from test_mergeq import SEARCH, Build, World
from test_sizing import ns

PKG_OLD = json.dumps(
    {"name": "x", "dependencies": {"leftpad": "1.0.0"}, "jest": {"testMatch": ["**/*.test.js"]}}
)
PKG_DEPS = json.dumps(
    {"name": "x", "dependencies": {"leftpad": "1.0.1"}, "jest": {"testMatch": ["**/*.test.js"]}}
)
PKG_JEST = json.dumps(
    {"name": "x", "dependencies": {"leftpad": "1.0.0"}, "jest": {"setupFiles": ["./hijack.js"]}}
)
PKG_BABEL = json.dumps(
    {"name": "x", "dependencies": {"leftpad": "1.0.0"}, "jest": {"testMatch": ["**/*.test.js"]}, "babel": {}}
)


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_canonical(tmp_path_factory.mktemp("canon"))


def _stage(repo, new: bytes, *, kind: CardKind = CardKind.BUILD):
    base_tree = mktree(repo, {"package.json": PKG_OLD.encode()})
    card = replace(BUILD_CARD, kind=kind, owns_paths=("package.json",))
    if kind is not CardKind.BUILD:
        card = replace(card, acceptance=None)
    to = mktree(repo, {"package.json": new}, base=base_tree)
    return pipeline.nonexec_stage(
        repo, card=card, from_tree=base_tree, to_tree=to, acceptance_paths=ACC_PATHS
    )


def test_a_build_card_may_change_package_json_dependencies(repo) -> None:
    ne = _stage(repo, PKG_DEPS.encode())
    assert "package_json_test_config" not in {f.code for f in ne.failures}, ne.failures


@pytest.mark.parametrize("new", [PKG_JEST, PKG_BABEL])
def test_a_build_card_may_not_change_the_jest_or_babel_key(repo, new: str) -> None:
    ne = _stage(repo, new.encode())
    fails = [f for f in ne.failures if f.code == "package_json_test_config"]
    assert fails and "jest·babel" in fails[0].detail_ko


def test_an_unreadable_package_json_is_refused(repo) -> None:
    ne = _stage(repo, PKG_OLD.encode() + b"\n\xff\xfe")
    assert "package_json_test_config" in {f.code for f in ne.failures}


def test_a_plan_card_may_change_the_jest_key(repo) -> None:
    ne = _stage(repo, PKG_JEST.encode(), kind=CardKind.PLAN)
    assert "package_json_test_config" not in {f.code for f in ne.failures}


def test_nonexec_without_texts_takes_the_strict_side() -> None:
    ch = nonexec.PathChange(path="package.json", status="M", new_mode="100644", old_mode="100644")
    out = nonexec.check([ch], kind=CardKind.CHORE, owns_paths=("package.json",), acceptance_paths=())
    assert [f.code for f in out] == ["package_json_test_config"]


def test_the_import_hijack_message_names_metadata_and_shadow_modules() -> None:
    ch = nonexec.PathChange(path="calendar.py", status="M", new_mode="100644", old_mode="100644")
    out = nonexec.check([ch], kind=CardKind.CHORE, owns_paths=("**",), acceptance_paths=())
    msg = next(f.detail_ko for f in out if f.code == "import_hijack")
    assert ".egg-info" in msg and "표준 라이브러리" in msg


# --------------------------------------------------------------------------- sizing, merge, intake


def test_sizing_marks_a_jest_change_sensitive_and_a_deps_change_not() -> None:
    deps = actual_size([ns("package.json", 1, 1)], pyproject_texts={"package.json": (PKG_OLD, PKG_DEPS)})
    assert "package.json" not in deps.sensitive_paths and deps.dependency_paths == ("package.json",)
    jest = actual_size([ns("package.json", 1, 1)], pyproject_texts={"package.json": (PKG_OLD, PKG_JEST)})
    assert "package.json" in jest.sensitive_paths
    unread = actual_size([ns("package.json", 1, 1)])
    assert "package.json" in unread.sensitive_paths  # strict side
    assert jest.size is Size.LARGE


def test_sizing_texts_include_package_json() -> None:
    from orch.gitops import Change

    ch = Change(
        status="M",
        path="package.json",
        old_mode="100644",
        new_mode="100644",
        old_blob="a" * 40,
        new_blob="b" * 40,
        is_symlink=False,
    )
    texts = pyproject_texts([ch], lambda blob: PKG_OLD if blob.startswith("a") else PKG_JEST)
    assert texts == {"package.json": (PKG_OLD, PKG_JEST)}


def test_a_merge_that_changes_the_jest_key_is_sensitive(tmp_path) -> None:
    from orch.envbuild import MANAGER_GITCONFIG
    from orch.gitops import Git

    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    w = World(tmp_path, Git(cfg))
    try:
        t = w.test_card()
        b = w.build_card(t)
        w.advance_main({"package.json": PKG_OLD.encode()})
        job = Build(w, b, SEARCH)
        w.advance_main({"package.json": PKG_DEPS.encode()})
        assert not job.candidate().touched_sensitive
        w.advance_main({"package.json": PKG_JEST.encode()})
        assert job.candidate().sensitive_hits == ("package.json",)
    finally:
        w.conn.close()


def test_a_plan_card_owning_package_json_is_raised_to_standard() -> None:
    result = run(base_file() + [_plan(["package.json"])])
    assert result.ok, result.errors
    assert by_slug(result)["P1"].spec.size_planned is Size.STANDARD
