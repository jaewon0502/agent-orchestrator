"""Review round 3, cluster pin (unit level): build_card_pin, mergeq own paths, intake.

T2/T4 (a test no build card runs never rides to main with a build), T10 (helper files
under a broad test-card glob reach every build), T9/T19 (build cards that could never
pass the non-exec rules are refused at intake). Manager-level runs are in
tests/test_review3_pin_manager.py.
"""

from __future__ import annotations

import dataclasses
from pathlib import Path
from typing import Any

import pytest

from orch import cards, mergeq
from orch.acceptance import Pin
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import Git
from orch.manager.schedule import build_card_pin, placement_rules, runs_as_test
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState
from test_cards import base_file, codes, run
from test_mergeq import SEARCH, T0, Build, World

# --------------------------------------------------------------------------- build_card_pin


def _card(cid: str, kind: CardKind, acc: Acceptance | None) -> Card:
    spec = CardSpec(slug=cid, kind=kind, title=cid, instructions="x", owns_paths=(), acceptance=acc)
    return Card(id=cid, goal_id="G1", repo_id="R1", lineage_id="L" + cid, spec=spec, state=CardState.WAITING)


def _pin(paths: tuple[str, ...], files: tuple[str, ...]) -> Pin:
    return Pin(
        card_id="T1",
        ref="refs/orch/acceptance/T1",
        commit="0" * 40,
        tree="1" * 40,
        paths=paths,
        file_hashes={f: "h" for f in files},
    )


def _shared(own_test_glob: str) -> tuple[Any, Any, Any]:
    t1 = _card("T1", CardKind.TEST, Acceptance(card="", paths=(own_test_glob,), test_ids=()))
    b1 = _card("B1", CardKind.BUILD, Acceptance(card="T1", paths=("t/a/**",), test_ids=("test_a",)))
    b2 = _card("B2", CardKind.BUILD, Acceptance(card="T1", paths=("t/b/**",), test_ids=("test_b",)))
    return t1, b1, b2


def test_a_test_under_the_test_cards_own_paths_never_rides_with_a_build():
    """T2/T4: shared/test_roundtrip.py needs both builds; the first to merge must not
    bring it to main. The shared case data still goes with every build (S10)."""
    t1, b1, b2 = _shared("t/shared/**")
    files = ("t/a/test_a.py", "t/b/test_b.py", "t/shared/test_roundtrip.py", "t/shared/cases.json")
    full = _pin(("t/shared/**", "t/a/**", "t/b/**"), files)
    for b, mine in ((b1, "t/a/test_a.py"), (b2, "t/b/test_b.py")):
        p = build_card_pin(full, b, t1, [t1, b1, b2])
        assert set(p.file_hashes) == {mine, "t/shared/cases.json"}
        assert "t/shared/**" not in p.paths and "t/shared/cases.json" in p.paths
    # Alone on its test card, a build still does not carry a test it does not own.
    alone = build_card_pin(full, b1, t1, [t1, b1])
    assert set(alone.file_hashes) == {"t/a/test_a.py", "t/shared/cases.json"}


def test_a_data_only_test_card_glob_is_still_carried_whole():
    t1, b1, b2 = _shared("t/helpers/**")
    full = _pin(("t/helpers/**", "t/a/**", "t/b/**"), ("t/a/test_a.py", "t/b/test_b.py", "t/helpers/c.json"))
    p = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert p.paths == ("t/a/**", "t/helpers/**")


def test_a_broad_test_card_glob_carries_its_helper_files_one_by_one():
    """T10: T1's own glob t/** covers both builds' paths. Before, it was dropped whole,
    so helpers/cases.json reached no build and every honest attempt failed."""
    t1, b1, b2 = _shared("t/**")
    files = (
        "t/a/test_a.py",
        "t/b/test_b.py",
        "t/helpers/cases.json",
        "t/helpers/util.py",
        "t/helpers/test_shared.py",
        "t/helpers/odd*.json",
        "t/test_top.py",
    )
    full = _pin(("t/**", "t/a/**", "t/b/**"), files)
    p1 = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert set(p1.file_hashes) == {"t/a/test_a.py", "t/helpers/cases.json", "t/helpers/util.py"}
    assert p1.paths == ("t/a/**", "t/helpers/cases.json", "t/helpers/util.py")
    # A cancelled sibling's red tests stay out (R0), the helpers still go.
    gone = dataclasses.replace(b2, state=CardState.CANCELLED)
    p_gone = build_card_pin(full, b1, t1, [t1, b1, gone])
    assert set(p_gone.file_hashes) == set(p1.file_hashes)


def test_a_helper_directory_is_carried_as_one_glob():
    """check-pin (T10 efficiency): one literal glob per helper file made every match
    O(files x globs) (2500 files: 28 s in acceptance.narrow). A directory under the
    broad glob with only carried files goes in as one ``dir/**`` glob."""
    t1, b1, b2 = _shared("t/**")
    data = tuple(f"t/helpers/data/case{i}.json" for i in range(3000))
    files = ("t/a/test_a.py", "t/b/test_b.py", "t/test_top.py", "t/helpers/util.py", *data)
    full = _pin(("t/**", "t/a/**", "t/b/**"), files)
    p1 = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert p1.paths == ("t/a/**", "t/helpers/**")
    assert set(p1.file_hashes) == {"t/a/test_a.py", "t/helpers/util.py", *data}
    # A test file next to the helpers keeps that directory out; its subdirectory goes whole.
    odd = ("t/helpers/test_shared.py", "t/helpers/odd*.json", "t/helpers/data/x?.json")
    full2 = _pin(full.paths, (*files, *odd))
    p2 = build_card_pin(full2, b1, t1, [t1, b1, b2])
    assert p2.paths == ("t/a/**", "t/helpers/data/**", "t/helpers/util.py")
    assert set(p2.file_hashes) == {"t/a/test_a.py", "t/helpers/util.py", "t/helpers/data/x?.json", *data}


def test_a_helper_directory_a_sibling_glob_reaches_is_not_carried_whole():
    """A sibling build's glob that could name a path under the directory keeps it literal."""
    t1 = _card("T1", CardKind.TEST, Acceptance(card="", paths=("t/**",), test_ids=()))
    b1 = _card("B1", CardKind.BUILD, Acceptance(card="T1", paths=("t/a/**",), test_ids=("test_a",)))
    b2 = _card("B2", CardKind.BUILD, Acceptance(card="T1", paths=("t/*/test_b*.py",), test_ids=("test_b",)))
    full = _pin(("t/**", "t/a/**", "t/*/test_b*.py"), ("t/a/test_a.py", "t/b/test_b1.py", "t/h/c.json"))
    p1 = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert p1.paths == ("t/a/**", "t/h/c.json")


def test_placement_rules_name_each_builds_paths_and_the_data_only_shared_path():
    t1, b1, b2 = _shared("t/shared/**")
    lines = placement_rules(t1, [t1, b1, b2])
    assert lines[0].startswith("build 카드 B1의 수락 테스트(test_a)") and "(t/a/**)" in lines[0]
    assert lines[1].startswith("build 카드 B2의 수락 테스트(test_b)") and "(t/b/**)" in lines[1]
    assert "(t/shared/**)에는 테스트가 읽는 데이터" in lines[2] and "종단 수락 카드" in lines[3]
    # A test card whose own paths are a build's paths has no data-only line.
    t_same = _card("T1", CardKind.TEST, Acceptance(card="", paths=("t/a/**",), test_ids=()))
    assert not any("데이터" in ln for ln in placement_rules(t_same, [t_same, b1, b2]))
    gone = dataclasses.replace(b2, state=CardState.CANCELLED)
    assert not any("B2" in ln for ln in placement_rules(t1, [t1, b1, gone]))


@pytest.mark.parametrize(
    ("path", "test"),
    [
        ("tests/acceptance/test_x.py", True),
        ("tests/acceptance/x_test.py", True),
        ("web/__tests__/x.js", True),
        ("web/x.spec.ts", True),
        ("pkg/x_test.go", True),
        ("tests/integration.rs", True),
        ("tests/acceptance/TEST_X.PY", True),
        ("tests/acceptance/cases.json", False),
        ("tests/acceptance/helpers/util.py", False),
        ("tests/acceptance/testcases.txt", False),
        ("tests/common/mod.rs", False),
        ("tests/acceptance/conftest_data.yaml", False),
    ],
)
def test_runs_as_test_names(path: str, test: bool) -> None:
    assert runs_as_test(path) is test


# --------------------------------------------------------------------------- mergeq own paths


@pytest.fixture
def w(tmp_path: Path):
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    world = World(tmp_path, Git(cfg))
    yield world
    world.conn.close()


A_GLOB, H_GLOB = "tests/acceptance/a/**", "tests/acceptance/**"
A_FILE = "tests/acceptance/a/test_mul.py"
B_FILE = "tests/acceptance/b/test_sub.py"
H_DATA = "tests/acceptance/helpers/cases.json"
H_TEST = "tests/acceptance/helpers/test_shared.py"
RED = b"def test_x():\n    from src.nothing import x\n    assert x()\n"


def _candidate(job: Build, own: tuple[str, ...]) -> mergeq.Candidate:
    return mergeq.build_candidate(
        job.w.canonical,
        card=job.w.get(job.card.id),
        base_commit=job.base,
        start_tree=job.start,
        result_tree=job.result,
        acceptance_globs=job.globs,
        own_globs=own,
        verdict_id=job.verdict_id,
        attempt_id=job.attempt_id,
        now=T0 + 10,
    )


def test_candidate_takes_single_helper_files_of_the_test_card(w: World) -> None:
    """T10: the pin of a build may name single files under AP(T); the candidate takes
    them from the start tree and nothing else of the broad glob."""
    t = w.test_card(globs=(H_GLOB, A_GLOB))
    acc = Acceptance(card=t.id, paths=(A_GLOB,), test_ids=("test_x",))
    b = w.card(CardKind.BUILD, acceptance=acc)
    acc_files: dict[str, bytes | None] = {A_FILE: RED, H_DATA: b"[[2, 3, 6]]\n", H_TEST: RED, B_FILE: RED}
    job = Build(w, b, SEARCH, acc_files=acc_files, globs=(H_GLOB, A_GLOB))
    cand = _candidate(job, (A_GLOB, H_DATA))
    assert cand.ok and not cand.empty
    files = w.files(cand.commit or "")
    assert {A_FILE, H_DATA, "src/search.py"} <= files
    assert H_TEST not in files and B_FILE not in files
    assert w.content(cand.commit or "", H_DATA) == b"[[2, 3, 6]]\n"
    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED


def test_candidate_takes_a_helper_directory_of_the_test_card(w: World) -> None:
    """check-pin (T10): the pin of a build may name ``dir/**`` under a broad AP(T) glob."""
    t = w.test_card(globs=(H_GLOB, A_GLOB))
    acc = Acceptance(card=t.id, paths=(A_GLOB,), test_ids=("test_x",))
    b = w.card(CardKind.BUILD, acceptance=acc)
    data = "tests/acceptance/data/cases.json"
    acc_files: dict[str, bytes | None] = {A_FILE: RED, data: b"[[2, 3, 6]]\n", H_TEST: RED, B_FILE: RED}
    job = Build(w, b, SEARCH, acc_files=acc_files, globs=(H_GLOB, A_GLOB))
    cand = _candidate(job, (A_GLOB, "tests/acceptance/data/**"))
    assert cand.ok and not cand.empty
    files = w.files(cand.commit or "")
    assert {A_FILE, data, "src/search.py"} <= files
    assert H_TEST not in files and B_FILE not in files
    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED


def test_candidate_refuses_own_paths_outside_the_pin(w: World) -> None:
    t = w.test_card(globs=(A_GLOB,))
    acc = Acceptance(card=t.id, paths=(A_GLOB,), test_ids=("test_x",))
    b = w.card(CardKind.BUILD, acceptance=acc)
    job = Build(w, b, SEARCH, acc_files={A_FILE: RED}, globs=(A_GLOB,))
    for own in ((A_GLOB, "tests/other/cases.json"), (A_GLOB, "tests/acceptance/*.json"), ("tests/**",)):
        with pytest.raises(ValueError):
            _candidate(job, own)


# --------------------------------------------------------------------------- intake


def _with_b1_owns(owns: list[str]) -> list[dict[str, Any]]:
    data = base_file()
    data[1]["owns_paths"] = owns
    return data


@pytest.mark.parametrize(
    "owns",
    [
        ["tests/unit/test_calc_extra.py"],
        ["tests/unit/**"],
        ["src/search/**", "tests/test_search.py"],
        ["testdata/**"],
        ["src/search/**", "web/__tests__/**"],
    ],
)
def test_build_card_owning_only_test_files_is_refused(owns: list[str]) -> None:
    """T9/T19: nonexec fails every build change to a test file (test_added/test_modified)."""
    res = run(_with_b1_owns(owns))
    assert codes(res) == {cards.E_TEST_FILE}
    assert all("chore 카드" in e.message_ko for e in res.errors)


@pytest.mark.parametrize("owns", [["src/search/**"], ["src/**/*.py"], ["calc.py", "arith.py"]])
def test_build_card_owning_product_files_is_accepted(owns: list[str]) -> None:
    assert run(_with_b1_owns(owns)).ok


def test_chore_card_may_own_test_files() -> None:
    data = base_file()
    data.append(
        {
            "slug": "CH",
            "kind": "chore",
            "title": "테스트 이름 바꾸기",
            "instructions": "Update the unit tests.",
            "owns_paths": ["tests/unit/**"],
        }
    )
    assert run(data).ok


@pytest.mark.parametrize(
    "owns",
    [
        ["vendor/pkg.dist-info/**"],
        ["src/mod.cpython-312.so"],
        ["web/addon.node"],
    ],
)
def test_build_card_owning_import_hijack_names_is_refused(owns: list[str]) -> None:
    """T9: nonexec fails any non-plan change to these (import_hijack)."""
    res = run(_with_b1_owns(owns))
    assert codes(res) == {cards.E_PROTECTED}
    assert "임포트 가로채기" in res.errors[0].message_ko


@pytest.mark.parametrize("owns", [["calendar.py"], ["src/pdb.py"], ["json/__init__.py"], ["pytest.py"]])
def test_build_card_owning_a_runner_or_stdlib_module_name_is_sent_to_a_plan_card(owns: list[str]) -> None:
    """T9 (check-pin): nonexec lets a non-plan card only delete these (shadow modules),
    so the refusal says so and sends deletes and renames to a plan card."""
    res = run(_with_b1_owns(owns))
    assert codes(res) == {cards.E_PROTECTED}
    msg = res.errors[0].message_ko
    assert "지우기만" in msg and "plan 카드" in msg and "임포트 가로채기" not in msg


def test_src_queue_is_an_ordinary_module_now() -> None:
    """Round 3 narrowed the src/ shadow list (T1/T15); intake follows the same rule."""
    assert run(_with_b1_owns(["src/queue.py"])).ok


def test_plan_card_may_own_an_import_hijack_name() -> None:
    data = base_file()
    data.append(
        {
            "slug": "P1",
            "kind": "plan",
            "title": "모듈 이름 정리",
            "instructions": "Rename the module.",
            "owns_paths": ["calendar.py"],
        }
    )
    assert run(data).ok


def test_test_cards_own_test_ids_must_belong_to_a_build_card() -> None:
    """T2: test_both lives under T1's own paths and no build card runs it; refused."""
    data = base_file()
    data[0]["owns_paths"] = ["tests/acceptance/search/**", "tests/acceptance/common/**"]
    data[0]["acceptance"] = {"paths": ["tests/acceptance/common/**"], "test_ids": ["test_both"]}
    res = run(data)
    assert codes(res) == {cards.E_UNCLAIMED_TEST_IDS}
    assert "종단 수락 카드" in res.errors[0].message_ko
    # Shared data paths without test ids of their own stay fine.
    data[0]["acceptance"] = {"paths": ["tests/acceptance/common/**"]}
    assert run(data).ok


def test_own_test_ids_next_to_shared_paths_are_refused_even_when_a_build_lists_them() -> None:
    """check-pin: following the advice by listing test_both on B1 while the file stays
    under T1's own shared path left B1 to fail 'required id missing' three times (the
    pin carries no test file from there). Intake now says where tests go instead."""
    data = base_file()
    data[0]["owns_paths"] = ["tests/acceptance/search/**", "tests/acceptance/common/**"]
    data[0]["acceptance"] = {"paths": ["tests/acceptance/common/**"], "test_ids": ["test_both"]}
    data[1]["acceptance"]["test_ids"].append("test_both")
    res = run(data)
    assert codes(res) == {cards.E_UNCLAIMED_TEST_IDS}
    msg = res.errors[0].message_ko
    assert "tests/acceptance/common/**" in msg and "데이터·도우미 파일만" in msg
    assert "build 카드의 acceptance.paths 아래" in msg and "종단 수락 카드" in msg


@pytest.mark.parametrize(
    "own_id",
    [
        "test_rank_order",
        "tests/acceptance/search/test_search.py::test_rank_order",
        "tests/acceptance/search/test_search.py::test_rank_order[1-2]",
    ],
)
def test_own_test_ids_match_build_ids_like_the_criteria_do(own_id: str) -> None:
    """check-pin: ids match as criteria.match_test_ids matches them (a '::'-suffix)."""
    data = base_file()
    data[0]["acceptance"] = {"paths": ["tests/acceptance/search/**"], "test_ids": [own_id]}
    assert run(data).ok
    data[0]["acceptance"]["test_ids"] = ["test_search.py::test_rank_order"]
    assert run(data).ok
    data[0]["acceptance"]["test_ids"] = [own_id]
    data[1]["acceptance"]["test_ids"] = ["tests/acceptance/search/test_search.py::test_rank_order"]
    assert run(data).ok


def test_own_test_id_no_build_lists_is_still_refused() -> None:
    data = base_file()
    data[0]["acceptance"] = {"paths": ["tests/acceptance/search/**"], "test_ids": ["test_other"]}
    assert codes(run(data)) == {cards.E_UNCLAIMED_TEST_IDS}
    data[0]["acceptance"]["test_ids"] = ["x::test_rank_order_two"]
    assert codes(run(data)) == {cards.E_UNCLAIMED_TEST_IDS}
