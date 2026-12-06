"""Round-4 review, intake cluster (U4, U5, U12, U13, U14).

Intake refusals follow what the checks allow (``checks.is_test_file``), and every
refusal names a way out that works.
"""

from __future__ import annotations

import itertools
from typing import Any

import pytest

from orch import cards
from orch import protected as prot
from orch.checks import is_test_file, nonexec
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState, DoneCriterion
from test_cards import base_file, codes, run, stored


def _with_b1_owns(owns: list[str]) -> list[dict[str, Any]]:
    data = base_file()
    data[1]["owns_paths"] = owns
    return data


# --------------------------------------------------------------------------- U4


NON_CODE_TEST_NAMES = [
    "api/openapi.spec.yaml",
    "docker-compose.test.yml",
    "config/settings.test.json",
    "web/src/locales/en.test.json",
    "docs/login.spec.md",
]


@pytest.mark.parametrize("path", NON_CODE_TEST_NAMES)
def test_build_card_may_own_product_data_named_like_a_test(path: str) -> None:
    """U4: the checks treat these as product files (T8); intake agrees."""
    assert not is_test_file(path)
    change = [nonexec.PathChange(path, "M", "100644", "100644")]
    owns = ["src/search/**", path]
    assert (
        nonexec.check(change, kind=CardKind.BUILD, owns_paths=owns, acceptance_paths=["tests/acceptance/**"])
        == []
    )
    res = run(_with_b1_owns(owns))
    assert res.ok, res.errors


@pytest.mark.parametrize("glob", ["docs/*.spec.*", "config/*.test.*", "src/**/*.spec.*"])
def test_a_glob_naming_spec_data_and_spec_code_is_accepted(glob: str) -> None:
    """``*.spec.*`` names code specs (tests) and spec data (product): not only tests."""
    assert run(_with_b1_owns(["src/search/**", glob])).ok


# --------------------------------------------------------------------------- U12


TEST_ONLY_GLOBS = [
    "src/**/*.spec.ts",
    "src/**/*.test.tsx",
    "web/*.test.js",
    "web/**/*.spec.mjs",
    "web/src/*.test.ts.snap",
    "pkg/**/*_test.go",
    "src/**/test_*.py",
    "tests/unit/*.py",
]


@pytest.mark.parametrize("glob", TEST_ONLY_GLOBS)
def test_build_card_owning_only_js_ts_test_files_is_refused(glob: str) -> None:
    """U12: nonexec fails every build change under these (test_added / test_modified)."""
    res = run(_with_b1_owns(["src/search/**", glob]))
    assert codes(res) == {cards.E_TEST_FILE}, res.errors
    assert "chore 카드" in res.errors[0].message_ko


@pytest.mark.parametrize(
    "glob", ["src/**/*.ts", "src/**/*spec.ts", "src/*.spec", "src/**/*.test.*", "web/**"]
)
def test_build_card_owning_some_product_files_is_accepted(glob: str) -> None:
    assert run(_with_b1_owns(["src/search/**", glob])).ok


_FILLERS = ("", "a", "x.y", "tests", "test_", ".spec.json", "b/c")


def _expansions(glob: str) -> list[str]:
    """Sample paths the glob names: every wildcard filled with sample text."""
    parts = glob.split("/")
    holes = sum(1 if seg == "**" else seg.count("*") for seg in parts)
    out = []
    for fill in itertools.product(_FILLERS, repeat=holes):
        it = iter(fill)
        segs = []
        for seg in parts:
            if seg == "**":
                segs.append(next(it))
            else:
                segs.append("".join(next(it).replace("/", "") if ch == "*" else ch for ch in seg))
        path = "/".join(s for s in segs if s != "")
        if path and prot.glob_match(path, glob):
            out.append(path)
    return out


@pytest.mark.parametrize("glob", TEST_ONLY_GLOBS)
def test_a_refused_glob_names_only_what_the_checks_call_tests(glob: str) -> None:
    """The refusal is sound: every sample path of a refused glob is a test file."""
    assert cards._names_only_test_files(glob)
    samples = _expansions(glob)
    assert samples
    assert all(is_test_file(p) for p in samples), [p for p in samples if not is_test_file(p)]


# --------------------------------------------------------------------------- U5


def _earlier_goal_merged() -> list[Card]:
    """Goal G0 merged a build whose acceptance tests live under tests/acceptance/**."""
    spec = CardSpec(
        slug="B0",
        kind=CardKind.BUILD,
        title="b",
        instructions="i",
        owns_paths=("calc.py",),
        acceptance=Acceptance(card="C00001", paths=("tests/acceptance/**",), test_ids=("test_mul",)),
        done_criteria=(DoneCriterion(runner="pytest", argv=("pytest",)),),
    )
    return [stored(spec, "C00002", goal="G0", state=CardState.MERGED)]


RENAME_OWNS = ["calc.py", "arith.py", "tests/acceptance/test_mul.py"]


def _rename_card(kind: str) -> dict[str, Any]:
    return {
        "slug": "RN",
        "kind": kind,
        "title": "calc를 arith로",
        "instructions": "Rename.",
        "owns_paths": RENAME_OWNS,
    }


def test_rename_touching_an_earlier_goals_acceptance_test_is_sent_to_a_plan_card() -> None:
    """U5: the chore card the build refusal pointed to is refused too; every message
    now names the plan card, which is accepted."""
    e2e = base_file()[2]
    old = _earlier_goal_merged()
    test_card = {
        "slug": "T2",
        "kind": "test",
        "title": "t",
        "instructions": "Write tests.",
        "owns_paths": ["tests/acc_rename/**"],
        "done_criteria": [{"runner": "pytest", "argv": ["pytest", "tests/acc_rename"]}],
    }
    build = dict(_rename_card("build"))
    build["acceptance"] = {"card": "T2", "paths": ["tests/acc_rename/**"], "test_ids": ["test_arith"]}
    build["done_criteria"] = test_card["done_criteria"]
    res = run([test_card, build, e2e], existing=old)
    assert codes(res) == {cards.E_TEST_FILE, cards.E_ACCEPTANCE_OVERLAP}
    assert all("plan 카드" in e.message_ko for e in res.errors), res.errors

    res = run([_rename_card("chore"), e2e], existing=old)
    assert codes(res) == {cards.E_ACCEPTANCE_OVERLAP}
    assert "plan 카드" in res.errors[0].message_ko

    assert run([_rename_card("plan"), e2e], existing=old).ok


def test_chore_card_near_a_new_test_cards_paths_is_told_to_narrow() -> None:
    data = base_file()
    data.append(
        {
            "slug": "CH",
            "kind": "chore",
            "title": "t",
            "instructions": "i",
            "owns_paths": ["tests/acceptance/search/fixtures/**"],
            "depends_on": ["B1"],
        }
    )
    res = run(data)
    assert codes(res) == {cards.E_ACCEPTANCE_OVERLAP}
    assert "밖으로 좁히" in res.errors[0].message_ko


# --------------------------------------------------------------------------- U13


def _two_builds_one_broad_test_card(own_ids: list[str]) -> list[dict[str, Any]]:
    crit = {"runner": "pytest", "argv": ["pytest", "tests/acceptance", "-q"]}
    return [
        {
            "slug": "T",
            "kind": "test",
            "title": "t",
            "instructions": "Write tests.",
            "owns_paths": ["tests/acceptance/**"],
            "acceptance": {"paths": ["tests/acceptance/**"], "test_ids": own_ids},
            "done_criteria": [crit],
        },
        {
            "slug": "BM",
            "kind": "build",
            "title": "mul",
            "instructions": "x",
            "owns_paths": ["calc.py"],
            "acceptance": {"card": "T", "paths": ["tests/acceptance/mul/**"], "test_ids": ["test_mul"]},
            "done_criteria": [crit],
        },
        {
            "slug": "BS",
            "kind": "build",
            "title": "sub",
            "instructions": "x",
            "owns_paths": ["subm.py"],
            "acceptance": {"card": "T", "paths": ["tests/acceptance/sub/**"], "test_ids": ["test_sub"]},
            "done_criteria": [crit],
        },
        base_file()[2],
    ]


def test_broad_test_card_glob_holding_the_builds_paths_may_repeat_their_ids() -> None:
    """U13: tests/acceptance/** holds both builds' paths, and each own id is one a build
    lists; the tests can sit under the builds' paths (the red check places them)."""
    assert run(_two_builds_one_broad_test_card(["test_mul", "test_sub"])).ok


def test_broad_test_card_glob_with_an_unclaimed_own_id_is_still_refused() -> None:
    res = run(_two_builds_one_broad_test_card(["test_mul", "test_div"]))
    assert codes(res) == {cards.E_UNCLAIMED_TEST_IDS}
    msg = res.errors[0].message_ko
    assert "test_div" in msg and "밖이라" not in msg


# --------------------------------------------------------------------------- U14


def test_own_short_id_over_build_parameter_ids_names_the_parameter_way_out() -> None:
    """U14: kept refused (intake cannot know every parameter case), but the message
    says what the build lists and how to match it."""
    data = base_file()
    data[0]["acceptance"] = {"paths": ["tests/acceptance/search/**"], "test_ids": ["test_rank_order"]}
    data[1]["acceptance"]["test_ids"] = ["test_rank_order[asc]", "test_rank_order[desc]", "test_empty"]
    res = run(data)
    assert codes(res) == {cards.E_UNCLAIMED_TEST_IDS}
    msg = res.errors[0].message_ko
    assert "매개변수" in msg and "test_rank_order[asc]" in msg
    assert "쓰는 build 카드가 없어" not in msg
    # Both ways out the message names are accepted.
    data[0]["acceptance"]["test_ids"] = ["test_rank_order[asc]", "test_rank_order[desc]"]
    assert run(data).ok
    data[0]["acceptance"]["test_ids"] = ["test_rank_order"]
    data[1]["acceptance"]["test_ids"] = ["test_rank_order", "test_empty"]
    assert run(data).ok


@pytest.mark.parametrize(
    "glob", ["src/**/*.ts", "src/**/*spec.ts", "src/**/*.test.*", "docs/*.spec.*", "web/**"]
)
def test_an_accepted_glob_also_names_product_files(glob: str) -> None:
    assert not cards._names_only_test_files(glob)
    assert any(not is_test_file(p) for p in _expansions(glob))
