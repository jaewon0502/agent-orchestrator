"""Python side of the merge queue parity test (crates/orch-engine/tests/mergeq_parity.rs).

Builds seeded inputs and prints, as JSON, each with the frozen reference's answer:
- ``sensitive_reason`` on paths, with and without acceptance paths;
- ``reuse_decision`` on a card and a candidate, the store's FAIL and PASS lookups faked and
  logged, so the order of the reads is compared too;
- ``predict_conflicts`` on path sets (git faked), ``order_queue``, ``e2e_gate`` and
  ``merge_blockers`` on queued rows and cards.

Usage: python3 -I mergeq_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys
from types import SimpleNamespace

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import mergeq as mq  # noqa: E402
from orch.model import Card, CardKind, CardSpec, CardState, MergeStatus, Size  # noqa: E402
from orch.store import repo as store  # noqa: E402

rng = random.Random(20261217)

SHARP_S = "\u00df"
KELVIN = "\u212a"
LONG_S = "\u017f"
SEGMENTS = [
    "src",
    "lib",
    "app",
    "docs",
    "Auth",
    "OAUTH2",
    "authz.py",
    "billing",
    "BillingService.ts",
    "payments",
    "pay",
    "ment",
    "migrations",
    "Migrate.sql",
    "migrat",
    "db",
    ".env",
    ".ENV.local",
    "x.env",
    "env",
    "a" + LONG_S + "th",
    "AUT\u1e96",
    "p" + KELVIN + "g",
    "u" + SHARP_S,
    "AU\u0307TH",
    "",
    "tests",
    "acceptance",
    "x.py",
]
WHOLE = [
    "pyproject.toml",
    "package.json",
    ".github/workflows/ci.yml",
    "CLAUDE.md",
    "AGENTS.md",
    ".orch/runner.toml",
    "conftest.py",
    "tests/conftest.py",
    "tests/acceptance/a/test_a.py",
    "docs/contracts/api.json",
    ".gitattributes",
    "src/app.py",
    "README.md",
]
ACC = ["tests/acceptance/a/**", "tests/acceptance/a/test_a.py", "tests/e2e/**", "src/**"]


def some(pool: list, lo: int, hi: int) -> list:
    return [rng.choice(pool) for _ in range(rng.randint(lo, hi))]


def sensitive_case() -> dict:
    if rng.random() < 0.3:
        path = rng.choice(WHOLE)
    else:
        path = "/".join(some(SEGMENTS, 1, 4))
    acc = some(ACC, 0, 2)
    return {"path": path, "acc": acc, "reason": mq.sensitive_reason(path, acceptance_paths=acc)}


# ---------------------------------------------------------------------------
# Cards

CARD_IDS = [f"C0000{n}" for n in range(1, 9)]
STATES = list(CardState)


def card(cid: str, goal: str, deps: list[str] | None = None) -> Card:
    kind = rng.choice([CardKind.BUILD, CardKind.BUILD, CardKind.TEST, CardKind.CHORE, CardKind.PLAN])
    e2e = kind is CardKind.TEST and rng.random() < 0.3
    spec = CardSpec(
        slug="s",
        kind=kind,
        title="t",
        instructions="i",
        depends_on=tuple(deps if deps is not None else some(CARD_IDS + ["C00099"], 0, 3)),
        end_to_end=e2e,
    )
    state = rng.choice(STATES + [CardState.MERGED, CardState.PINNED, CardState.QUEUED] * 2)
    ref = rng.choice([None, "", "refs/orch/acceptance/x", "refs/orch/acceptance/x"])
    return Card(
        id=cid, goal_id=goal, repo_id="R1", lineage_id="L1", spec=spec, state=state, acceptance_ref=ref
    )


def card_out(c: Card) -> list:
    return [
        c.id,
        c.goal_id,
        c.spec.kind.value,
        c.spec.end_to_end,
        c.state.value,
        c.acceptance_ref,
        list(c.spec.depends_on),
    ]


def e2e_card(cid: str, goal: str) -> Card:
    c = card(cid, goal)
    spec = CardSpec(
        slug="e",
        kind=CardKind.TEST,
        title="t",
        instructions="i",
        depends_on=c.spec.depends_on,
        end_to_end=True,
    )
    return Card(
        id=cid,
        goal_id=goal,
        repo_id="R1",
        lineage_id="L1",
        spec=spec,
        state=c.state,
        acceptance_ref=c.acceptance_ref,
    )


# ---------------------------------------------------------------------------
# reuse_decision

HITS = ["src/auth.py", "lib/billing/x.ts", "docs/a.md", "src/a.py", "src/b.py", "migrations/1.sql"]


class FakeStore:
    def __init__(self, fails: list[str], passed: tuple[str, str] | None) -> None:
        self.fails = fails
        self.passed = passed
        self.calls: list[list] = []

    def lineage_fails_by_patch_id(self, conn, card_id, patch_id, *, content_id=None):  # noqa: ANN001
        assert conn == "conn"
        self.calls.append(["fail", card_id, patch_id, content_id])
        return [SimpleNamespace(id=f) for f in self.fails]

    def find_pass_by_patch_id(self, conn, card_id, patch_id, *, content_id=None):  # noqa: ANN001
        assert conn == "conn"
        self.calls.append(["pass", card_id, patch_id, content_id])
        if self.passed is None:
            return None
        vid, head = self.passed
        return SimpleNamespace(id=vid, verdict=SimpleNamespace(head_sha=head))


def reuse_case() -> dict:
    c = e2e_card("C00001", "G1") if rng.random() < 0.15 else card("C00001", "G1")
    tree = rng.choice([None, "t1", "t1", "t1", "t1"])
    commit = rng.choice([None, "c1", "c1", "c1", "c1"])
    cand = mq.Candidate(
        card_id=rng.choice(["C00001"] * 12 + ["C00002"]),
        end_to_end=c.spec.end_to_end,
        main_ref="refs/heads/main",
        main_old="m",
        base_commit="b",
        tree=tree,
        commit=commit,
        conflicts=(),
        patch_id=rng.choice(["p1", "p2", ""]),
        diff_sha256="d",
        content_id=rng.choice(["k1", "k2", "", ""]),
        touched_context=rng.random() < 0.3,
        context_hits=tuple(some(HITS, 0, 8)),
        touched_sensitive=rng.random() < 0.4,
        sensitive_hits=tuple(some(HITS, 0, 8)),
        card_sensitive=rng.random() < 0.3,
        subject="s",
        verdict_id=None,
        attempt_id=None,
        judged_head=rng.choice([None, None, "h1", "h2"]),
    )
    size = rng.choice(list(Size))
    fails = some(["V1", "V2", "V3"], 0, 2) if rng.random() < 0.3 else []
    passed = rng.choice([None, ("V7", "h1"), ("V8", "h2"), ("V9", "h1")])
    fake = FakeStore(fails, passed)
    real = (store.lineage_fails_by_patch_id, store.find_pass_by_patch_id)
    store.lineage_fails_by_patch_id = fake.lineage_fails_by_patch_id
    store.find_pass_by_patch_id = fake.find_pass_by_patch_id
    try:
        r = mq.reuse_decision("conn", card=c, candidate=cand, effective_size=size)
        result = {
            "code": r.code.value,
            "verdict_id": r.verdict_id,
            "needs_fresh_judge": r.needs_fresh_judge,
            "blocked": r.blocked,
            "reason_ko": r.reason_ko,
            "prior_verdict_id": r.prior_verdict_id,
            "may_merge": r.may_merge,
        }
    except ValueError as e:
        result = {"error": str(e)}
    finally:
        store.lineage_fails_by_patch_id, store.find_pass_by_patch_id = real
    cand_out = {
        k: getattr(cand, k)
        for k in (
            "card_id",
            "tree",
            "commit",
            "patch_id",
            "content_id",
            "touched_context",
            "touched_sensitive",
            "card_sensitive",
            "judged_head",
        )
    }
    cand_out["context_hits"] = list(cand.context_hits)
    cand_out["sensitive_hits"] = list(cand.sensitive_hits)
    return {
        "card": card_out(c),
        "candidate": cand_out,
        "size": size.value,
        "fails": fails,
        "pass": list(passed) if passed else None,
        "result": result,
        "calls": fake.calls,
        "ok": cand.ok,
        "empty": cand.empty,
    }


# ---------------------------------------------------------------------------
# Conflicts, order, gates

PATHS = ["a.py", "b.py", "c.py", "d/e.py", "f.md", "A.py"]


class FakeCanonical:
    def __init__(self, paths: dict[str, list[str]]) -> None:
        self.paths = paths

    def changes(self, a: str, b: str) -> list:
        assert b == "result"
        return [SimpleNamespace(path=p) for p in self.paths[a]]


def conflict_case() -> dict:
    cids = rng.sample(CARD_IDS, rng.randint(0, 6))
    paths = {cid: some(PATHS, 0, 3) for cid in cids}
    got = mq.predict_conflicts(FakeCanonical(paths), {cid: (cid, "result") for cid in cids})
    return {"paths": [[cid, paths[cid]] for cid in cids], "counts": [[k, v] for k, v in got.items()]}


MERGE_IDS = ["M1", "M2", "M3", "M4", "M5", "M10", "M12", "M3\n", "M0", "Mx", "M007", "M99999999999"]


def order_case() -> dict:
    n = rng.randint(0, 8)
    rows = []
    for k in range(n):
        mid = rng.choice(MERGE_IDS) if rng.random() < 0.3 else f"M{k + 1}"
        rows.append(
            store.MergeRecord(
                id=mid,
                repo_id="R1",
                card_id=rng.choice(CARD_IDS[: max(2, n)]),
                status=MergeStatus.QUEUED,
                candidate_sha=None,
                expected_old_sha=None,
                patch_id=None,
                reason=None,
                enqueued_at=rng.choice([1.0, 2.0, 2.0, 3.5, 10.0, 0.0]),
                updated_at=0.0,
                merged_at=None,
            )
        )
    cards = {}
    for cid in CARD_IDS:
        if rng.random() < 0.85:
            goal = rng.choice(["G1", "G1", "G2"])
            cards[cid] = e2e_card(cid, goal) if rng.random() < 0.15 else card(cid, goal)
    conflicts = None
    if rng.random() < 0.6:
        conflicts = {cid: rng.randint(0, 3) for cid in CARD_IDS if rng.random() < 0.6}
    got = mq.order_queue(rows, cards, predicted_conflicts=conflicts)
    index = [next(i for i, r in enumerate(rows) if r is g) for g in got]
    return {
        "rows": [[r.id, r.card_id, r.enqueued_at] for r in rows],
        "cards": [card_out(c) for c in cards.values()],
        "conflicts": [[k, v] for k, v in conflicts.items()] if conflicts is not None else None,
        "order": index,
    }


def gate_case() -> dict:
    c = e2e_card("C00001", "G1") if rng.random() < 0.85 else card("C00001", "G1")
    others = [card(rng.choice(CARD_IDS), rng.choice(["G1", "G1", "G2"])) for _ in range(rng.randint(0, 7))]
    if rng.random() < 0.2:
        others.insert(rng.randint(0, len(others)), c)
    try:
        g = mq.e2e_gate(c, others)
        result = {"ready": g.ready, "waiting_on": list(g.waiting_on), "reason_ko": g.reason_ko}
    except ValueError as e:
        result = {"error": str(e)}
    return {"card": card_out(c), "goal_cards": [card_out(o) for o in others], "result": result}


def blockers_case() -> dict:
    cards = {}
    for cid in rng.sample(CARD_IDS, rng.randint(0, 8)):
        goal = rng.choice(["G1", "G1", "G2"])
        cards[cid] = e2e_card(cid, goal) if rng.random() < 0.15 else card(cid, goal)
    c = e2e_card("C00001", "G1") if rng.random() < 0.4 else card("C00001", "G1")
    if rng.random() < 0.5:
        cards[c.id] = c
    return {
        "card": card_out(c),
        "cards": [card_out(x) for x in cards.values()],
        "blockers": list(mq.merge_blockers(c, cards)),
    }


def main() -> None:
    out = {
        "sensitive": [sensitive_case() for _ in range(3000)],
        "reuse": [reuse_case() for _ in range(4000)],
        "conflicts": [conflict_case() for _ in range(800)],
        "order": [order_case() for _ in range(3000)],
        "gates": [gate_case() for _ in range(2000)],
        "blockers": [blockers_case() for _ in range(2000)],
        "constants": {
            "reason_paths_max": mq.REASON_PATHS_MAX,
            "sensitive_words": list(mq.SENSITIVE_WORDS),
        },
    }
    json.dump(out, sys.stdout, ensure_ascii=True)


main()
