"""orch.cards: card file parsing, §3.2 items 1-5 at intake, lineage attachment."""

from __future__ import annotations

import copy
import json
from dataclasses import replace
from typing import Any

import pytest

from orch import cards, ids
from orch.cards import CardFileError, IntakeResult, LineageInfo, intake, parse_cards
from orch.model import (
    Acceptance,
    Card,
    CardKind,
    CardSpec,
    CardState,
    DoneCriterion,
    Effect,
    Goal,
    GoalState,
    Runner,
    Size,
)

# ---------------------------------------------------------------------------
# Fixtures


def crit(*argv: str, runner: str = "pytest", **expect: int) -> dict[str, Any]:
    out: dict[str, Any] = {"runner": runner, "argv": list(argv)}
    if expect:
        out["expect"] = expect
    return out


def base_file() -> list[dict[str, Any]]:
    """A valid goal plan: one test card, one build card, one end-to-end card."""
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "검색 순서 수락 테스트",
            "instructions": "Write tests for rank order and empty input.",
            "owns_paths": ["tests/acceptance/search/**"],
            "done_criteria": [crit("pytest", "tests/acceptance/search", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "검색 순서 구현",
            "instructions": "Rank results by score.",
            "depends_on": [],
            "owns_paths": ["src/search/**"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/search/**"],
                "test_ids": ["test_rank_order", "test_empty"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance/search", "-q", tests_min=2)],
            "size_planned": "small",
            "effect_request": "SE1",
        },
        {
            "slug": "E2E",
            "kind": "test",
            "end_to_end": True,
            "title": "종단 수락",
            "instructions": "Whole flow.",
            "owns_paths": ["tests/e2e/**"],
            "acceptance": {"paths": ["tests/e2e/**"], "test_ids": ["test_full_flow"]},
            "done_criteria": [crit("python3", "-m", "pytest", "tests/e2e")],
        },
    ]


def text(data: Any) -> str:
    return json.dumps(data, ensure_ascii=False)


GOAL = Goal(id="G1", repo_id="R1", prompt="검색을 고친다", state=GoalState.ACTIVE)


class Issuer:
    def __init__(self, start: dict[ids.Kind, int] | None = None) -> None:
        self.next = dict(start or {})
        self.calls: list[ids.Kind] = []

    def __call__(self, kind: ids.Kind) -> str:
        self.calls.append(kind)
        n = self.next.get(kind, 1)
        self.next[kind] = n + 1
        return ids.format_id(kind, n)


def run(
    data: list[dict[str, Any]],
    *,
    goal: Goal = GOAL,
    existing: list[Card] | None = None,
    lineages: list[LineageInfo] | None = None,
    issuer: Issuer | None = None,
) -> IntakeResult:
    return intake(
        parse_cards(text(data)),
        goal=goal,
        existing_cards=existing or [],
        issue_id=issuer or Issuer(),
        lineages=lineages or [],
    )


def codes(result: IntakeResult | CardFileError) -> set[str]:
    return {e.code for e in result.errors}


def parse_codes(data: Any) -> set[str]:
    with pytest.raises(CardFileError) as exc:
        parse_cards(text(data) if not isinstance(data, str) else data)
    return codes(exc.value)


def stored(
    spec: CardSpec, cid: str, *, goal: str = "G1", lineage: str = "L1", state=CardState.WAITING
) -> Card:
    return Card(id=cid, goal_id=goal, repo_id="R1", lineage_id=lineage, spec=spec, state=state)


def by_slug(result: IntakeResult) -> dict[str, Card]:
    return {a.card.spec.slug: a.card for a in result.cards}


# ---------------------------------------------------------------------------
# Parsing (item 1 schema)


def test_valid_file_parses_both_shapes() -> None:
    specs = parse_cards(text(base_file()))
    assert [s.slug for s in specs] == ["T1", "B1", "E2E"]
    assert parse_cards(text({"cards": base_file()})) == specs
    b1 = specs[1]
    assert b1.kind is CardKind.BUILD
    assert b1.acceptance == Acceptance(
        card="T1", paths=("tests/acceptance/search/**",), test_ids=("test_rank_order", "test_empty")
    )
    assert b1.done_criteria[0].argv == ("pytest", "tests/acceptance/search", "-q")
    assert b1.done_criteria[0].expect.tests_min == 2
    # A test card's acceptance.card defaults to itself.
    assert specs[2].acceptance is not None and specs[2].acceptance.card == "E2E"


def test_trailing_slash_glob_is_normalized() -> None:
    data = base_file()
    data[1]["owns_paths"] = ["src/search/"]
    assert parse_cards(text(data))[1].owns_paths == ("src/search/**",)


@pytest.mark.parametrize(
    ("raw", "code"),
    [
        ("not json", cards.E_JSON),
        ('[{"slug": "a", "slug": "b"}]', cards.E_DUP_KEY),
        (
            '[{"slug": "A", "kind": "test", "title": "t", "instructions": "i", "timeout_min": NaN}]',
            cards.E_JSON,
        ),
        ("[]", cards.E_EMPTY_FILE),
        ('{"cards": [], "extra": 1}', cards.E_SHAPE),
        ('"x"', cards.E_SHAPE),
    ],
)
def test_file_level_errors(raw: str, code: str) -> None:
    assert code in parse_codes(raw)


@pytest.mark.parametrize(
    ("index", "patch", "code"),
    [
        (1, {"colour": "red"}, cards.E_UNKNOWN_KEY),
        (1, {"id": "C00009"}, cards.E_MANAGER_FIELD),
        (1, {"lineage_id": "L3"}, cards.E_MANAGER_FIELD),
        (1, {"size": "large"}, cards.E_MANAGER_FIELD),
        (1, {"runner": "R0"}, cards.E_MANAGER_FIELD),
        (1, {"verdict_policy": "skip"}, cards.E_MANAGER_FIELD),
        (1, {"goal_ref": "G1"}, cards.E_MANAGER_FIELD),
        (1, {"kind": "deploy"}, cards.E_ENUM),
        (1, {"size_planned": "huge"}, cards.E_ENUM),
        (1, {"effect_request": "SE9"}, cards.E_ENUM),
        (1, {"timeout_min": "45"}, cards.E_TIMEOUT),
        (1, {"timeout_min": True}, cards.E_TIMEOUT),
        (1, {"timeout_min": 0}, cards.E_TIMEOUT),
        (1, {"timeout_min": 721}, cards.E_TIMEOUT),
        (1, {"untrusted_inputs": "yes"}, cards.E_TYPE),
        (1, {"owns_paths": "src/**"}, cards.E_TYPE),
        (1, {"depends_on": [1]}, cards.E_TYPE),
        (1, {"title": "   "}, cards.E_EMPTY),
        (1, {"title": 5}, cards.E_TYPE),
        (1, {"instructions": ""}, cards.E_EMPTY),
        (1, {"title": "bad\x1b[31mred"}, cards.E_TEXT),
        (1, {"title": "rtl\u202etext"}, cards.E_TEXT),
        (1, {"instructions": "key sk-ant-api03-" + "a1B2c3D4" * 5}, cards.E_SECRET),
        (1, {"slug": "-bad"}, cards.E_SLUG),
        (1, {"slug": "has space"}, cards.E_SLUG),
        (1, {"slug": "x" * 65}, cards.E_SLUG),
        (1, {"slug": "C00001"}, cards.E_SLUG),
        (1, {"owns_paths": ["/etc/**"]}, cards.E_PATH),
        (1, {"owns_paths": ["src/../etc/**"]}, cards.E_PATH),
        (1, {"owns_paths": ["./src/**"]}, cards.E_PATH),
        (1, {"owns_paths": ["src\\win\\**"]}, cards.E_PATH),
        (1, {"owns_paths": ["C:/x/**"]}, cards.E_PATH),
        (1, {"owns_paths": ["sub/.git/hooks/**"]}, cards.E_PATH),
        (1, {"context_files": ["../secret.txt"]}, cards.E_PATH),
        (1, {"owns_paths": []}, cards.E_MISSING),
        (1, {"artifact_out_est_gb": -1}, cards.E_NUMBER),
        (1, {"end_to_end": True}, cards.E_KIND_FIELD),
        (1, {"acceptance": None}, cards.E_NO_ACCEPTANCE),
        (1, {"done_criteria": []}, cards.E_NO_CRITERIA),
        (0, {"done_criteria": []}, cards.E_NO_CRITERIA),
        (1, {"depends_on": ["T1", "T1"]}, cards.E_SHAPE),
    ],
)
def test_card_schema_errors(index: int, patch: dict[str, Any], code: str) -> None:
    data = base_file()
    data[index].update(patch)
    assert code in parse_codes(data)


@pytest.mark.parametrize("number", ["1e400", "1" + "0" * 400])
def test_out_of_range_numbers(number: str) -> None:
    # 1e400 parses to inf and a 401-digit int overflows float(); both are bad numbers, not crashes.
    raw = text(base_file()).replace(
        '"effect_request": "SE1"', f'"effect_request": "SE1", "artifact_out_est_gb": {number}'
    )
    assert cards.E_NUMBER in parse_codes(raw)


def test_missing_required_fields() -> None:
    data = base_file()
    del data[1]["title"]
    del data[1]["kind"]
    found = parse_codes(data)
    assert found == {cards.E_MISSING}


def test_acceptance_rules_per_kind() -> None:
    data = base_file()
    data.append(
        {
            "slug": "CH",
            "kind": "chore",
            "title": "t",
            "instructions": "i",
            "owns_paths": ["tests/fixtures/**"],
            "acceptance": {"card": "T1", "paths": ["x/**"], "test_ids": ["t"]},
        }
    )
    assert cards.E_KIND_FIELD in parse_codes(data)
    data = base_file()
    data[0]["acceptance"] = {"card": "B1", "paths": ["tests/acceptance/search/**"], "test_ids": []}
    assert cards.E_ACCEPTANCE_CARD in parse_codes(data)
    data = base_file()
    data[1]["acceptance"]["card"] = "B1"
    assert cards.E_ACCEPTANCE_CARD in parse_codes(data)
    data = base_file()
    data[1]["acceptance"]["test_ids"] = []
    assert cards.E_NO_TEST_IDS in parse_codes(data)
    data = base_file()
    data[1]["acceptance"]["extra"] = 1
    assert cards.E_UNKNOWN_KEY in parse_codes(data)


def test_test_card_acceptance_card_may_be_empty_or_self() -> None:
    for value in ("", "E2E"):
        data = base_file()
        data[2]["acceptance"]["card"] = value
        assert parse_cards(text(data))[2].acceptance.card == "E2E"  # type: ignore[union-attr]


def test_end_to_end_needs_its_own_acceptance() -> None:
    data = base_file()
    del data[2]["acceptance"]
    assert cards.E_NO_TEST_IDS in parse_codes(data)


def test_duplicate_slugs() -> None:
    data = base_file()
    data.append(copy.deepcopy(data[1]))
    assert cards.E_DUP_SLUG in parse_codes(data)


def test_errors_are_all_collected() -> None:
    data = base_file()
    data[0]["timeout_min"] = 0
    data[1]["colour"] = "x"
    data[2]["owns_paths"] = ["/abs"]
    with pytest.raises(CardFileError) as exc:
        parse_cards(text(data))
    assert {e.slug for e in exc.value.errors} == {"T1", "B1", "E2E"}
    assert all(e.message_ko for e in exc.value.errors)


# ---------------------------------------------------------------------------
# done_criteria argv (§3.1)


@pytest.mark.parametrize(
    ("runner", "argv"),
    [
        ("pytest", ["pytest", "tests/acceptance", "-q", "-k", "rank or empty"]),
        ("pytest", ["python", "-m", "pytest", "-x", "-rA", "-p", "no:cacheprovider"]),
        ("pytest", ["python3", "-m", "pytest", "-pno:randomly", "tests/a.py::test_x"]),
        ("pytest", ["pytest", "-q", "tests;rm -rf ~"]),  # metacharacters are plain argv text
        ("vitest", ["npx", "vitest", "run", "tests/acceptance"]),
        ("vitest", ["vitest", "run", "-t", "rank"]),
        ("jest", ["npx", "jest", "tests/acceptance"]),
        ("jest", ["jest", "--ci"]),
        ("go", ["gotestsum", "--format", "short", "--", "./..."]),
    ],
)
def test_argv_allowed(runner: str, argv: list[str]) -> None:
    data = base_file()
    data[1]["done_criteria"] = [{"runner": runner, "argv": argv}]
    parse_cards(text(data))


@pytest.mark.parametrize(
    ("runner", "argv", "needle"),
    [
        ("go", ["go", "test", "./...", "-run", "TestRank"], "gotestsum"),
        ("cargo", ["cargo", "nextest", "run", "--workspace"], "cargo nextest"),
    ],
)
def test_argv_refused_when_r2_cannot_inject_junit(runner: str, argv: list[str], needle: str) -> None:
    # Intake dry-runs the R2 JUnit injection, so a card is never accepted and refused later (§3.1).
    data = base_file()
    data[1]["done_criteria"] = [{"runner": runner, "argv": argv}]
    with pytest.raises(CardFileError) as e:
        parse_cards(text(data))
    assert needle in str(e.value)


@pytest.mark.parametrize(
    ("runner", "argv", "code"),
    [
        ("pytest", ["sh", "-c", "pytest"], cards.E_ARGV),
        ("pytest", ["bash", "run.sh"], cards.E_ARGV),
        ("pytest", ["-c", "pytest"], cards.E_ARGV),
        ("pytest", ["/usr/bin/pytest"], cards.E_ARGV),
        ("pytest", ["./pytest"], cards.E_ARGV),
        ("pytest", ["python", "-c", "import pytest"], cards.E_ARGV),
        ("pytest", ["env", "pytest"], cards.E_ARGV),
        ("pytest", ["make", "test"], cards.E_ARGV),
        ("vitest", ["npx", "-y", "vitest"], cards.E_ARGV),
        ("go", ["go", "run", "."], cards.E_ARGV),
        ("cargo", ["cargo", "test"], cards.E_ARGV),
        ("mocha", ["mocha"], cards.E_RUNNER),
        # JUnit/report output belongs to the manager (§3.1).
        ("pytest", ["pytest", "--junitxml=out.xml"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--junit-xml", "out.xml"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--junit_xml=out.xml"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--junit-prefix=x"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-o", "junit_family=xunit2"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-ojunit_suite_name=x"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--override-ini=junit_logging=all"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--result-log=x"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--json-report"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--html=r.html"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-p", "evil_plugin"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-pevil"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-c", "other.ini"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "-qp", "evil"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--rootdir=sub"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--reruns", "3"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--snapshot-update"], cards.E_REPORT_FLAG),
        ("pytest", ["pytest", "--inline-snapshot=fix"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--reporter=junit"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--reporter", "junit"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--outputFile=out.xml"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--outputFile.junit=out.xml"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "-u"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--config", "other.ts"], cards.E_REPORT_FLAG),
        ("vitest", ["npx", "vitest", "--passWithNoTests"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "--reporters=jest-junit"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "--json", "--outputFile=x.json"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "--testResultsProcessor=x"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "--updateSnapshot"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "-c", "x.js"], cards.E_REPORT_FLAG),
        ("jest", ["jest", "--setupFiles=x.js"], cards.E_REPORT_FLAG),
        ("go", ["gotestsum", "--junitfile", "out.xml"], cards.E_REPORT_FLAG),
        ("go", ["gotestsum", "--jsonfile=x"], cards.E_REPORT_FLAG),
        ("go", ["gotestsum", "--raw-command", "--", "x"], cards.E_REPORT_FLAG),
        ("go", ["gotestsum", "--rerun-fails"], cards.E_REPORT_FLAG),
        ("go", ["go", "test", "-exec", "x", "./..."], cards.E_REPORT_FLAG),
        ("go", ["go", "test", "-toolexec=x"], cards.E_REPORT_FLAG),
        ("go", ["go", "test", "-json"], cards.E_REPORT_FLAG),
        ("go", ["go", "test", "./...", "-update"], cards.E_REPORT_FLAG),
        ("cargo", ["cargo", "nextest", "run", "--message-format", "libtest-json"], cards.E_REPORT_FLAG),
        ("cargo", ["cargo", "nextest", "run", "--profile", "ci"], cards.E_REPORT_FLAG),
        ("cargo", ["cargo", "nextest", "run", "-P", "ci"], cards.E_REPORT_FLAG),
        ("cargo", ["cargo", "nextest", "run", "--retries", "3"], cards.E_REPORT_FLAG),
        ("cargo", ["cargo", "nextest", "run", "--tool-config-file=x"], cards.E_REPORT_FLAG),
        # Paths outside the repo.
        ("pytest", ["pytest", "/etc/tests"], cards.E_ARGV),
        ("pytest", ["pytest", "../other/tests"], cards.E_ARGV),
        ("pytest", ["pytest", "--basetemp=/tmp/x"], cards.E_ARGV),
        ("pytest", ["pytest", "~/tests"], cards.E_ARGV),
    ],
)
def test_argv_refused(runner: str, argv: list[str], code: str) -> None:
    data = base_file()
    data[1]["done_criteria"] = [{"runner": runner, "argv": argv}]
    assert code in parse_codes(data)


@pytest.mark.parametrize("argv", [[], "pytest -q", ["pytest", 3]])
def test_argv_must_be_string_array(argv: Any) -> None:
    data = base_file()
    data[1]["done_criteria"] = [{"runner": "pytest", "argv": argv}]
    assert cards.E_ARGV in parse_codes(data)


@pytest.mark.parametrize(
    ("index", "expect", "ok"),
    [
        (1, {"failed": 1}, False),
        (1, {"skipped": 1}, False),
        (0, {"skipped": 2}, False),  # test card criteria are acceptance criteria too
        (1, {"tests_min": 0}, False),
        (1, {"tests_min": -1}, False),
        (1, {"tests_min": "2"}, False),
        (1, {"tests_min": 5}, True),
        (1, {"flaky": 0}, False),
    ],
)
def test_expect_rules(index: int, expect: dict[str, Any], ok: bool) -> None:
    data = base_file()
    data[index]["done_criteria"] = [{"runner": "pytest", "argv": ["pytest"], "expect": expect}]
    if ok:
        parse_cards(text(data))
    else:
        assert parse_codes(data) & {cards.E_EXPECT, cards.E_UNKNOWN_KEY}


def test_chore_criteria_may_allow_skips() -> None:
    data = base_file()
    data.append(
        {
            "slug": "CH",
            "kind": "chore",
            "title": "fixtures",
            "instructions": "add shared fixtures",
            "owns_paths": ["tests/fixtures/shared/**"],
            "done_criteria": [crit("pytest", "tests/fixtures", skipped=1)],
        }
    )
    parse_cards(text(data))


def test_refused_flag_helper() -> None:
    assert cards.refused_flag("pytest", ["pytest", "-p", "no:cacheprovider"], 1) is None
    assert cards.refused_flag("pytest", ["pytest", "-p"], 1) is not None
    assert cards.refused_flag("pytest", ["pytest", "-k", "junit"], 2) is None  # a value, not a flag
    assert cards.refused_flag("pytest", ["pytest", "--"], 1) is None


# ---------------------------------------------------------------------------
# Intake: success path, ids, references


def test_intake_accepts_and_issues_ids_in_order() -> None:
    issuer = Issuer()
    result = run(base_file(), issuer=issuer)
    assert result.ok, result.errors
    got = by_slug(result)
    assert [a.card.id for a in result.cards] == ["C00001", "C00002", "C00003"]
    assert issuer.calls[:3] == [ids.Kind.CARD] * 3
    b1 = got["B1"]
    assert b1.spec.acceptance is not None and b1.spec.acceptance.card == "C00001"
    assert got["E2E"].spec.acceptance is not None and got["E2E"].spec.acceptance.card == "C00003"
    assert b1.goal_id == "G1" and b1.repo_id == "R1" and b1.state is CardState.WAITING
    # Three disjoint footprints, three new lineages.
    assert {a.card.lineage_id for a in result.cards} == {"L1", "L2", "L3"}
    assert all(a.new_lineage for a in result.cards)
    assert [li.id for li in result.new_lineages] == ["L1", "L2", "L3"]


def test_no_ids_issued_on_error() -> None:
    data = base_file()
    data[1]["effect_request"] = "SE4"
    issuer = Issuer()
    result = run(data, issuer=issuer)
    assert not result.ok and result.cards == ()
    assert issuer.calls == []


def test_depends_on_resolves_to_ids_new_and_existing() -> None:
    old = stored(
        CardSpec(slug="OLD", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("lib/**",)),
        "C00007",
        state=CardState.MERGED,
    )
    data = base_file()
    data[1]["depends_on"] = ["OLD", "T1"]
    data.append({**copy.deepcopy(data[1]), "slug": "B2", "depends_on": ["C00007", "B1"]})
    data[-1]["acceptance"]["paths"] = ["tests/acceptance/b2/**"]  # §3.1: split T1's paths
    data[0]["owns_paths"].append("tests/acceptance/b2/**")
    result = run(data, existing=[old], issuer=Issuer({ids.Kind.CARD: 8}))
    assert result.ok, result.errors
    got = by_slug(result)
    assert got["B1"].spec.depends_on == ("C00007", "C00008")
    assert got["B2"].spec.depends_on == ("C00007", got["B1"].id)


def test_unknown_and_cancelled_refs() -> None:
    data = base_file()
    data[1]["depends_on"] = ["NOPE"]
    assert cards.E_REF in codes(run(data))
    gone = stored(
        CardSpec(slug="GONE", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("lib/**",)),
        "C00009",
        state=CardState.CANCELLED,
    )
    data = base_file()
    data[1]["depends_on"] = ["GONE"]
    assert cards.E_REF in codes(run(data, existing=[gone]))


def test_refs_to_other_goals_do_not_resolve() -> None:
    other = stored(
        CardSpec(slug="X", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("lib/**",)),
        "C00009",
        goal="G2",
    )
    data = base_file()
    data[1]["depends_on"] = ["X"]
    assert cards.E_REF in codes(run(data, existing=[other]))


def test_slug_taken_by_existing_card() -> None:
    old = stored(
        CardSpec(slug="B1", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("lib/**",)),
        "C00009",
    )
    assert cards.E_SLUG_TAKEN in codes(run(base_file(), existing=[old]))


def test_closed_goal_refused() -> None:
    assert cards.E_GOAL in codes(run(base_file(), goal=replace(GOAL, state=GoalState.DONE)))


def test_intake_revalidates_specs_built_in_code() -> None:
    bad = CardSpec(slug="x y", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("/abs",))
    result = intake([bad], goal=GOAL, existing_cards=[], issue_id=Issuer(), lineages=[])
    assert {cards.E_SLUG, cards.E_PATH} <= codes(result)


# ---------------------------------------------------------------------------
# Item 1: cycles


def test_cycle_via_depends_on() -> None:
    data = base_file()
    data.append({**copy.deepcopy(data[1]), "slug": "B2", "owns_paths": ["src/b2/**"], "depends_on": ["B3"]})
    data.append({**copy.deepcopy(data[1]), "slug": "B3", "owns_paths": ["src/b3/**"], "depends_on": ["B2"]})
    result = run(data)
    assert codes(result) == {cards.E_CYCLE}
    assert "B2" in result.errors[0].message_ko and "B3" in result.errors[0].message_ko


def test_self_dependency_is_a_cycle() -> None:
    data = base_file()
    data[1]["depends_on"] = ["B1"]
    assert cards.E_CYCLE in codes(run(data))


def test_cycle_via_acceptance_edge() -> None:
    # The build waits for its test card's pin; a test card that waits for the build is a loop.
    data = base_file()
    data[0]["depends_on"] = ["B1"]
    assert cards.E_CYCLE in codes(run(data))


# ---------------------------------------------------------------------------
# Item 2: path separation and protected files


def _build(slug: str, owns: list[str], **extra: Any) -> dict[str, Any]:
    card = copy.deepcopy(base_file()[1])
    # §3.1: build cards sharing T1 split its acceptance paths; _plus makes T1 own this one too.
    card["acceptance"]["paths"] = [f"tests/acceptance/{slug.lower()}/**"]
    card.update(slug=slug, owns_paths=owns, **extra)
    return card


def _plus(*builds: dict[str, Any]) -> list[dict[str, Any]]:
    """base_file() plus build cards; T1 also owns the acceptance paths of those naming it."""
    data = base_file()
    for b in builds:
        if b["acceptance"]["card"] == "T1":
            data[0]["owns_paths"] += b["acceptance"]["paths"]
    return data + list(builds)


def test_concurrent_overlap_refused() -> None:
    data = _plus(_build("B2", ["src/search/rank.py"]))
    result = run(data)
    assert codes(result) == {cards.E_OVERLAP}
    assert "B1" in result.errors[0].message_ko and "B2" in result.errors[0].message_ko


def test_ordered_overlap_allowed() -> None:
    data = _plus(_build("B2", ["src/search/rank.py"], depends_on=["B1"]))
    assert run(data).ok


def test_transitive_order_allows_overlap() -> None:
    data = _plus(
        _build("B2", ["src/other/**"], depends_on=["B1"]),
        _build("B3", ["src/search/**"], depends_on=["B2"]),
    )
    assert run(data).ok


@pytest.mark.parametrize(
    ("owns", "overlap"),
    [
        (["src/**"], True),
        (["src/search/x.py"], True),
        (["**/rank.py"], True),
        (["src/other/**"], False),
        (["lib/**"], False),
    ],
)
def test_overlap_matrix_against_src_search(owns: list[str], overlap: bool) -> None:
    data = _plus(_build("B2", owns))
    assert (cards.E_OVERLAP in codes(run(data))) is overlap


def test_build_owns_overlapping_acceptance_paths_refused() -> None:
    data = base_file()
    data[1]["owns_paths"] = ["src/search/**", "tests/**"]
    result = run(data)
    assert cards.E_ACCEPTANCE_OVERLAP in codes(result)


def test_build_owns_overlapping_stored_acceptance_paths_refused() -> None:
    old_test = stored(
        CardSpec(
            slug="OT",
            kind=CardKind.TEST,
            title="t",
            instructions="i",
            owns_paths=("tests/acceptance/login/**",),
            acceptance=Acceptance(card="C00009", paths=("tests/acceptance/login/**",), test_ids=("t_login",)),
            done_criteria=(DoneCriterion(runner="pytest", argv=("pytest",)),),
        ),
        "C00009",
        goal="G0",
        state=CardState.MERGED,
    )
    data = base_file()
    data[1]["owns_paths"] = ["src/search/**", "tests/acceptance/login/helpers.py"]
    assert cards.E_ACCEPTANCE_OVERLAP in codes(run(data, existing=[old_test]))


def test_chore_cannot_own_acceptance_paths() -> None:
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
    assert cards.E_ACCEPTANCE_OVERLAP in codes(run(data))


def test_test_card_owning_more_than_acceptance_paths_refused() -> None:
    data = base_file()
    data[0]["owns_paths"] = ["tests/acceptance/search/**", "src/search/helpers.py"]
    assert cards.E_TEST_OWNS in codes(run(data))


def test_test_card_not_covering_build_acceptance_paths_refused() -> None:
    data = base_file()
    data[0]["owns_paths"] = ["tests/acceptance/search/rank/**"]
    assert cards.E_TEST_OWNS in codes(run(data))


def test_test_card_without_acceptance_paths_refused() -> None:
    data = base_file()
    data.append(
        {
            "slug": "T2",
            "kind": "test",
            "title": "t",
            "instructions": "i",
            "owns_paths": ["tests/acceptance/other/**"],
            "done_criteria": [crit("pytest")],
        }
    )
    assert cards.E_TEST_OWNS in codes(run(data))


def test_build_against_stored_test_card_by_id() -> None:
    old_test = stored(
        CardSpec(
            slug="OT",
            kind=CardKind.TEST,
            title="t",
            instructions="i",
            owns_paths=("tests/acceptance/login/**",),
            done_criteria=(DoneCriterion(runner="pytest", argv=("pytest",)),),
        ),
        "C00009",
        state=CardState.PINNED,
    )
    data = base_file() + [
        _build(
            "B2",
            ["src/login/**"],
            acceptance={"card": "C00009", "paths": ["tests/acceptance/login/**"], "test_ids": ["test_login"]},
        )
    ]
    result = run(data, existing=[old_test])
    assert result.ok, result.errors
    assert by_slug(result)["B2"].spec.acceptance.card == "C00009"  # type: ignore[union-attr]


@pytest.mark.parametrize(
    "owns",
    [
        ".github/workflows/ci.yml",
        ".github/workflows/**",
        "CLAUDE.md",
        "src/CLAUDE.md",
        ".claude/**",
        "tests/unit/conftest.py",
        "**/conftest.py",
        "docs/contracts/**",
        "src/__snapshots__/**",
        ".gitattributes",
        ".orch/runner.Dockerfile",
        "pytest.ini",
    ],
)
def test_non_plan_cards_cannot_own_protected_files(owns: str) -> None:
    data = base_file()
    data[1]["owns_paths"] = ["src/search/**", owns]
    assert cards.E_PROTECTED in codes(run(data))


def test_broad_globs_are_left_to_the_diff_check() -> None:
    data = base_file()
    data[1]["owns_paths"] = ["src/**"]  # may contain src/conftest.py; checked on the real diff (§8.1)
    assert run(data).ok


@pytest.mark.parametrize("kind", ["build", "plan"])
def test_control_files_refused_for_every_kind(kind: str) -> None:
    data = base_file()
    data.append(
        {
            "slug": "P1",
            "kind": kind,
            "title": "t",
            "instructions": "i",
            "owns_paths": ["config/routes.toml"],
            "depends_on": ["B1"],
            **({"acceptance": copy.deepcopy(data[1]["acceptance"])} if kind == "build" else {}),
            **({"done_criteria": copy.deepcopy(data[1]["done_criteria"])} if kind == "build" else {}),
        }
    )
    assert cards.E_CONTROL in codes(run(data))


def _plan(owns: list[str], size: str = "small") -> dict[str, Any]:
    return {
        "slug": "P1",
        "kind": "plan",
        "title": "보호 파일 정리",
        "instructions": "update conftest",
        "owns_paths": owns,
        "size_planned": size,
        "depends_on": ["B1"],
    }


@pytest.mark.parametrize(
    ("owns", "raised"),
    [
        (["tests/conftest.py"], True),
        ([".github/**"], True),
        (["docs/**"], True),  # overlaps docs/contracts/**
        (["tests/acceptance/search/helpers.py"], True),
        (["pyproject.toml"], True),
        (["docs/decisions/**"], True),  # DN-36: decision records are plan-only
        (["docs/decisions/0001-search.md"], True),
    ],
)
def test_plan_touching_protected_is_raised_to_standard(owns: list[str], raised: bool) -> None:
    result = run(base_file() + [_plan(owns)])
    assert result.ok, result.errors
    card = by_slug(result)["P1"]
    assert (card.spec.size_planned is Size.STANDARD) is raised
    notes = next(a.notes_ko for a in result.cards if a.card.spec.slug == "P1")
    assert bool(notes) is raised


def test_plan_already_large_keeps_size() -> None:
    result = run(base_file() + [_plan(["tests/conftest.py"], size="large")])
    assert by_slug(result)["P1"].spec.size_planned is Size.LARGE


# ---------------------------------------------------------------------------
# Item 3: acceptance card and machine criteria


def test_acceptance_card_must_be_a_test_card() -> None:
    data = base_file() + [_build("B2", ["src/b2/**"])]
    data[-1]["acceptance"]["card"] = "B1"
    assert cards.E_ACCEPTANCE_CARD in codes(run(data))


def test_acceptance_card_must_exist() -> None:
    data = base_file()
    data[1]["acceptance"]["card"] = "T9"
    assert cards.E_ACCEPTANCE_CARD in codes(run(data))


def test_end_to_end_card_cannot_be_one_builds_acceptance() -> None:
    data = base_file()
    data[1]["acceptance"] = {"card": "E2E", "paths": ["tests/e2e/**"], "test_ids": ["test_full_flow"]}
    assert cards.E_ACCEPTANCE_CARD in codes(run(data))


def test_build_without_criteria_refused_at_intake() -> None:
    spec = parse_cards(text(base_file()))
    spec[1] = replace(spec[1], done_criteria=())
    result = intake(spec, goal=GOAL, existing_cards=[], issue_id=Issuer(), lineages=[])
    assert cards.E_NO_CRITERIA in codes(result)


# ---------------------------------------------------------------------------
# Item 4: exactly one end-to-end card


def _e2e_spec() -> CardSpec:
    return parse_cards(text(base_file()))[2]


def test_end_to_end_missing() -> None:
    data = base_file()[:2]
    assert codes(run(data)) == {cards.E_E2E_MISSING}


def test_end_to_end_duplicate_in_file() -> None:
    data = base_file()
    second = copy.deepcopy(data[2])
    second.update(slug="E2E2", owns_paths=["tests/e2e2/**"])
    second["acceptance"]["paths"] = ["tests/e2e2/**"]
    data.append(second)
    assert cards.E_E2E_DUP in codes(run(data))


def test_end_to_end_may_be_omitted_when_stored() -> None:
    old = stored(replace(_e2e_spec(), acceptance=replace(_e2e_spec().acceptance, card="C00001")), "C00001")
    assert run(base_file()[:2], existing=[old]).ok


def test_end_to_end_stored_plus_new_is_duplicate() -> None:
    old = stored(replace(_e2e_spec(), slug="OLDE2E"), "C00001")
    assert cards.E_E2E_DUP in codes(run(base_file(), existing=[old]))


def test_cancelled_end_to_end_does_not_count() -> None:
    old = stored(replace(_e2e_spec(), slug="OLDE2E"), "C00001", state=CardState.CANCELLED)
    assert run(base_file(), existing=[old]).ok


# ---------------------------------------------------------------------------
# Item 5: effects


@pytest.mark.parametrize(
    ("effect", "code"),
    [("SE4", cards.E_SE4), ("SE3", cards.E_SE3)],
)
def test_se3_se4_refused(effect: str, code: str) -> None:
    data = base_file()
    data[1]["effect_request"] = effect
    assert codes(run(data)) == {code}


def test_se4_refused_even_if_goal_allows_it() -> None:
    goal = replace(GOAL, allowed_effects=tuple(Effect))
    data = base_file()
    data[1]["effect_request"] = "SE4"
    assert cards.E_SE4 in codes(run(data, goal=goal))


def test_effect_above_goal_permission() -> None:
    goal = replace(GOAL, allowed_effects=(Effect.SE0,))
    data = base_file()
    data[1]["effect_request"] = "SE1"
    errs = run(data, goal=goal).errors
    assert {(e.code, e.slug) for e in errs if e.slug == "B1"} == {(cards.E_EFFECT, "B1")}
    assert run(data, goal=replace(GOAL, allowed_effects=(Effect.SE0, Effect.SE1))).ok


def test_se2_on_a_default_goal_names_r2_placement_not_the_goal_permission_dn05() -> None:
    """A default goal allows SE0-SE1 only: an SE2 card still gets the DN-05 reason (P1c)."""
    data = base_file()
    data[1]["effect_request"] = "SE2"
    result = run(data)  # default GOAL
    assert codes(result) == {cards.E_PLACEMENT}
    (err,) = result.errors
    assert "P1c" in err.message_ko and "SE2 카드" in err.message_ko


@pytest.mark.parametrize(
    ("change", "needle"),
    [
        ({"untrusted_inputs": True}, "untrusted_inputs"),
        ({"untrusted_inputs": True, "effect_request": "SE1"}, "untrusted_inputs"),
        ({"effect_request": "SE2"}, "SE2 카드"),
    ],
)
def test_cards_needing_an_r2_worker_are_refused_until_p1c_dn05(change: dict, needle: str) -> None:
    """§6.1: never on the Mac R1; R2 worker placement is P1c (owner decision 2026-12-07)."""
    goal = replace(GOAL, allowed_effects=(Effect.SE0, Effect.SE1, Effect.SE2))
    data = base_file()
    data[1].update(change)
    result = run(data, goal=goal)
    assert codes(result) == {cards.E_PLACEMENT}
    (err,) = result.errors
    assert err.slug == "B1" and needle in err.message_ko and "P1c" in err.message_ko
    assert cards.runner_for(parse_cards(text([data[1]]))[0]) is Runner.R2


def test_runner_for_and_placement_table_dn05() -> None:
    spec = parse_cards(text([base_file()[1]]))[0]
    assert cards.runner_for(spec) is Runner.R1 and cards.placement_problem(spec) is None
    r2 = replace(spec, untrusted_inputs=True)
    assert cards.placement_problem(r2) is not None
    # Once P1c adds R2 workers, intake takes the card and flags it for R2 placement.
    assert cards.placement_problem(r2, frozenset({Runner.R1, Runner.R2})) is None
    assert GOAL.allowed_effects == (Effect.SE0, Effect.SE1)  # P1a-DEFAULT: no SE2 by default


# ---------------------------------------------------------------------------
# Base tree (DN-14): what intake reads from main's files

BASE = frozenset(
    {
        "README.md",
        "docs/contracts/search.schema.json",
        "src/search/rank.py",
        "src/statistics.py",
        "tests/test_util.py",
    }
)


def run_base(data: list[dict[str, Any]], *, base: frozenset[str] = BASE, **kw: Any) -> IntakeResult:
    return intake(
        parse_cards(text(data)),
        goal=GOAL,
        existing_cards=kw.get("existing") or [],
        issue_id=Issuer(),
        lineages=[],
        base_paths=base,
    )


def chore_card(slug: str, owns: str, **extra: Any) -> dict[str, Any]:
    return {
        "slug": slug,
        "kind": "chore",
        "title": slug,
        "instructions": "do it",
        "owns_paths": [owns],
        **extra,
    }


@pytest.mark.parametrize(
    "context", ["docs/contracts/search.schema.json", "docs/contracts", "docs/contracts/", "docs/**/*.json"]
)
def test_context_files_in_main_are_fine_dn14(context: str) -> None:
    data = base_file()
    data[1]["context_files"] = [context]
    assert run_base(data).ok


def test_context_file_nobody_provides_is_refused_dn14() -> None:
    data = base_file()
    data[1]["context_files"] = ["docs/contracts/serch.schema.json"]  # a typo
    result = run_base(data)
    assert codes(result) == {cards.E_CONTEXT_MISSING}
    assert "docs/contracts/serch.schema.json" in result.errors[0].message_ko
    assert run(data).ok  # without the base tree nothing is checked


def test_context_file_a_prior_card_makes_is_fine_dn14() -> None:
    data = base_file()
    # In the card's own owns, in its test card's (the pin it starts from) ...
    data[1]["context_files"] = ["src/search/new.py", "tests/acceptance/search/test_rank.py"]
    assert run_base(data).ok
    # ... and in a card it waits for, through another one.
    data = base_file() + [chore_card("C1", "docs/new/**"), chore_card("C2", "notes/**", depends_on=["C1"])]
    data[1]["depends_on"] = ["C2"]
    data[1]["context_files"] = ["docs/new/api.md"]
    assert run_base(data).ok
    # A card it does not wait for does not count.
    data[1]["depends_on"] = []
    assert codes(run_base(data)) == {cards.E_CONTEXT_MISSING}


def test_context_from_a_stored_dependency_dn14() -> None:
    old = stored(parse_cards(text([chore_card("OLD", "docs/new/**")]))[0], "C00009")
    data = base_file()
    data[1]["depends_on"] = ["C00009"]
    data[1]["context_files"] = ["docs/new/api.md"]
    assert run_base(data, existing=[old]).ok


@pytest.mark.parametrize(
    ("owns", "ok"),
    [
        ("src/queue.py", False),  # new standard-library name under src/
        ("statistics.py", False),  # at the root
        ("asyncio/__init__.py", False),
        ("src/statistics.py", True),  # main has it: change or delete is allowed
        ("src/statistics_extra.py", True),
        ("src/search/queue.py", True),  # not a top-level module
        ("src/queue*.py", True),  # a glob: the checks after the run decide
    ],
)
def test_new_stdlib_named_module_is_refused_dn14(owns: str, ok: bool) -> None:
    data = base_file()
    data[1]["owns_paths"] = ["src/search/**", owns]
    result = run_base(data)
    if ok:
        assert result.ok, result.errors
    else:
        assert codes(result) == {cards.E_NEW_STDLIB}
        assert owns in result.errors[0].message_ko and "표준 라이브러리" in result.errors[0].message_ko


def test_new_stdlib_module_plan_cards_and_runner_names_dn14() -> None:
    data = base_file()
    data.append({"slug": "P1", "kind": "plan", "title": "p", "instructions": "x", "owns_paths": ["queue.py"]})
    assert run_base(data).ok  # plan cards may add one
    data[1]["owns_paths"] = ["src/search/**", "queue.py"]
    data[1]["depends_on"] = ["P1"]
    assert run_base(data).ok  # the plan card before it makes the module
    data = base_file()
    data[1]["owns_paths"] = ["src/search/**", "src/pdb.py"]  # a runner shadow: refused once
    assert codes(run_base(data)) == {cards.E_PROTECTED}


def test_instruction_paths_outside_the_card_are_noted_dn14() -> None:
    data = base_file()
    data[1]["instructions"] = (
        "src/search/rank.py를 고치고 README.md에 적는다. tests/test_util.py도 맞춘다. "
        "docs/contracts/search.schema.json을 본다. new/file.py는 아직 없다."
    )
    result = run_base(data)
    assert result.ok
    notes = by_note(result, "B1")
    assert len(notes) == 3, notes
    assert any("'README.md'" in n and "owns_paths" in n for n in notes)
    assert any("'docs/contracts/search.schema.json'" in n for n in notes)
    assert any("'tests/test_util.py'" in n and "테스트 파일" in n for n in notes)
    # Named in context_files, the file is the card's own business.
    data[1]["context_files"] = ["docs/contracts/search.schema.json", "README.md"]
    assert len(by_note(run_base(data), "B1")) == 1


def by_note(result: IntakeResult, slug: str) -> list[str]:
    return [n for a in result.cards if a.card.spec.slug == slug for n in a.notes_ko]


def test_base_tree_problems_on_a_start_tree_dn14() -> None:
    spec = parse_cards(text([chore_card("C1", "src/queue.py", context_files=["docs/a.md", "README.md"])]))[0]
    probs = cards.base_tree_problems(spec, BASE)
    assert len(probs) == 2
    assert "docs/a.md" in probs[0] and "README.md" not in probs[0]
    assert "src/queue.py" in probs[1]
    assert cards.base_tree_problems(spec, BASE | {"docs/a.md", "src/queue.py"}) == []
    # A context file the card makes itself is not looked for in the start tree.
    own = parse_cards(text([chore_card("C2", "docs/**", context_files=["docs/new.md"])]))[0]
    assert cards.base_tree_problems(own, BASE) == []


def test_provided_paths_follow_stored_dependencies_dn18() -> None:
    (a,) = parse_cards(text([chore_card("A", "docs/a/**")]))
    (b,) = parse_cards(text([chore_card("B", "src/b.py")]))
    stored_cards = [stored(a, "C00001"), stored(replace(b, depends_on=("C00001",)), "C00002")]
    (c,) = parse_cards(text([chore_card("C", "src/c/")]))
    spec = replace(c, depends_on=("C00002",))
    assert cards.provided_paths(spec, stored_cards) == ["src/c/**", "src/b.py", "docs/a/**"]


# ---------------------------------------------------------------------------
# Lineage (§3.1, §5)


def test_join_existing_lineage_by_owns_overlap() -> None:
    lin = [LineageInfo(id="L4", owns_paths=("src/search/rank.py",), test_ids=())]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 5}))
    b1 = next(a for a in result.cards if a.card.spec.slug == "B1")
    assert b1.card.lineage_id == "L4" and not b1.new_lineage and not b1.blocked_by_hold
    assert {li.id for li in result.new_lineages} == {"L5", "L6"}


def test_join_existing_lineage_by_test_id() -> None:
    lin = [LineageInfo(id="L2", owns_paths=("src/old_search/**",), test_ids=("test_rank_order",))]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 3}))
    assert by_slug(result)["B1"].lineage_id == "L2"


def test_overlap_two_lineages_joins_oldest_and_reports() -> None:
    lin = [
        LineageInfo(id="L7", owns_paths=("src/search/a.py",)),
        LineageInfo(id="L3", owns_paths=("src/search/b.py",)),
    ]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 8}))
    b1 = next(a for a in result.cards if a.card.spec.slug == "B1")
    assert b1.card.lineage_id == "L3"
    assert b1.also_overlapped == ("L7",)
    assert any("L3" in n and "L7" in n for n in b1.notes_ko)


def test_held_lineage_blocks_new_card() -> None:
    lin = [LineageInfo(id="L1", owns_paths=("src/search/**",), held=True)]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 2}))
    assert result.ok  # accepted, but must not start until unhold
    b1 = next(a for a in result.cards if a.card.spec.slug == "B1")
    assert b1.blocked_by_hold and b1.held_lineages == ("L1",)
    others = [a for a in result.cards if a.card.spec.slug != "B1"]
    assert not any(a.blocked_by_hold for a in others)


def test_held_lineage_blocks_even_when_joining_an_older_one() -> None:
    lin = [
        LineageInfo(id="L1", owns_paths=("src/search/a.py",)),
        LineageInfo(id="L2", owns_paths=("src/search/b.py",), held=True),
    ]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 3}))
    b1 = next(a for a in result.cards if a.card.spec.slug == "B1")
    assert b1.card.lineage_id == "L1" and b1.blocked_by_hold and b1.held_lineages == ("L2",)


def test_new_lineage_for_disjoint_card() -> None:
    lin = [LineageInfo(id="L1", owns_paths=("lib/**",), test_ids=("test_other",))]
    result = run(base_file(), lineages=lin, issuer=Issuer({ids.Kind.LINEAGE: 2}))
    assert all(a.new_lineage for a in result.cards)
    assert "L1" not in {a.card.lineage_id for a in result.cards}


def test_cards_in_one_file_share_a_lineage_when_they_overlap() -> None:
    data = _plus(_build("B2", ["src/search/rank.py"], depends_on=["B1"]))
    result = run(data)
    got = by_slug(result)
    assert got["B2"].lineage_id == got["B1"].lineage_id
    b2 = next(a for a in result.cards if a.card.spec.slug == "B2")
    assert not b2.new_lineage


def test_build_and_its_test_card_get_separate_lineages() -> None:
    got = by_slug(run(base_file()))
    assert got["B1"].lineage_id != got["T1"].lineage_id


def test_new_lineages_carry_footprint() -> None:
    result = run(base_file())
    b1 = by_slug(result)["B1"]
    lin = next(li for li in result.new_lineages if li.id == b1.lineage_id)
    assert lin.owns_paths == ("src/search/**",)
    assert set(lin.test_ids) == {"test_rank_order", "test_empty"}
