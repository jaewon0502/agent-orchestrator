"""Exercise manager scheduling rules against the frozen reference for rules_parity.rs.

Usage: python3 -I rules_driver.py <repository>/src
"""

from __future__ import annotations

import json
import sys
from contextlib import nullcontext
from dataclasses import asdict
from itertools import product
from types import SimpleNamespace
from unittest.mock import patch

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch.acceptance import Pin  # noqa: E402
from orch.manager import repos, schedule  # noqa: E402
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState  # noqa: E402
from orch.store.repo import StrikeRecord  # noqa: E402

FILES = [
    "tests/a/test_a.py",
    "tests/b/test_b.py",
    "tests/b/fixtures.json",
    "tests/B/more.json",
    "tests/shared/cases/data.json",
    "tests/shared/cases/odd?.txt",
    "tests/shared/second.json",
    "tests/mixed/test_unclaimed.py",
    "tests/mixed/reader.py",
    "tests/mixed/case*.json",
    "tests/we?rd/helper.py",
    "tests/helper.py",
]
TEST_PATHS = [(), ("tests/**",), ("tests/shared/", "tests/mixed/**"), ("tests/**", "tests/shared/**")]
STATES = [CardState.PINNED, CardState.MERGED, CardState.HELD, CardState.CANCELLED]


def card(index: int, kind: CardKind, state: CardState = CardState.WAITING, **fields) -> Card:
    spec = CardSpec(slug=f"work{index}", kind=kind, title="Work", instructions="Do it", **fields)
    return Card(id=f"C{index:05}", goal_id="G1", repo_id="R1", lineage_id="L1", spec=spec, state=state)


def strike(index: int, card_id: str | None, *test_ids: str) -> StrikeRecord:
    return StrikeRecord(
        id=index,
        lineage_id="L1",
        card_id=card_id,
        test_ids=test_ids,
        attempt_id=None,
        verdict_id=None,
        reason=None,
        created_at=0.0,
        cleared_at=None,
    )


STRIKES = [
    strike(1, None),
    strike(2, "C00002"),
    strike(3, "C00003"),
    strike(4, "C00003", "tests/a/test_a.py::test_a[1]", "test_shared"),
    strike(5, "C00003", "test_a", "test_b"),
    strike(6, "C99999"),
]


def answered(cards: list[Card]) -> list[list[int]]:
    """Capture the ids reset_strikes_for clears, replacing only its store."""
    by_id = {c.id: c for c in cards}
    manager = SimpleNamespace(conn=nullcontext(), now=lambda: 0.0)
    cleared = []
    store = SimpleNamespace(
        open_strikes=lambda conn, lineage: STRIKES,
        get_card=lambda conn, cid: by_id.get(cid),
        clear_strikes=lambda conn, lineage, ids, now: cleared.extend(ids),
    )
    result = []
    with patch.object(schedule, "store", store):
        for c in cards:
            cleared.clear()
            schedule.ScheduleMixin.reset_strikes_for(manager, c)
            result.append(cleared.copy())
    return result


def case(paths: tuple[str, ...], state: CardState, sibling: CardState, e2e: bool) -> dict:
    test = card(
        1,
        CardKind.TEST,
        state,
        end_to_end=e2e,
        acceptance=Acceptance(card="C00001", paths=paths, test_ids=("test_a",)) if paths else None,
    )
    build = card(
        2,
        CardKind.BUILD,
        acceptance=Acceptance(card=test.id, paths=("tests/a/**",), test_ids=("test_a", "Suite::test_shared")),
    )
    other = card(
        3,
        CardKind.BUILD,
        sibling,
        depends_on=(test.id,),
        acceptance=Acceptance(card=test.id, paths=("tests/b/**",), test_ids=("test_b",)),
    )
    alone = card(4, CardKind.TEST, owns_paths=("suite/**", "suite/**"))
    cards = [
        test,
        build,
        other,
        alone,
        card(5, CardKind.PLAN, depends_on=(test.id, other.id)),
        card(6, CardKind.CHORE, depends_on=("C99999",)),
    ]
    by_id = {c.id: c for c in cards}
    full = Pin(
        card_id=test.id,
        ref="refs/orch/acceptance/C00001",
        tree="tree",
        commit="commit",
        paths=repos.test_card_paths(test, cards),
        file_hashes={f: str(i) for i, f in enumerate(FILES)},
    )
    narrow = schedule.build_card_pin(full, build, test, cards)
    return {
        "cards": [dict(asdict(c), slug=c.spec.slug, kind=c.spec.kind, updated_at=0.0) for c in cards],
        "expected": [
            {
                "builds": [b.id for b in repos.build_cards_of(c, cards)],
                "paths": repos.test_card_paths(c, cards),
                "ids": repos.test_card_ids(c, cards),
                "ready": repos.deps_ready(c, by_id),
            }
            for c in cards
        ],
        "goal": repos.goal_acceptance(cards),
        "cleared": answered(cards),
        "narrow": [narrow.paths, narrow.file_hashes],
    }


print(
    json.dumps(
        {
            "files": FILES,
            "strikes": [asdict(s) for s in STRIKES],
            "cases": [case(*args) for args in product(TEST_PATHS, STATES, STATES, (False, True))],
        }
    )
)
