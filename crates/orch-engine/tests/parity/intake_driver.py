"""Python side of the intake parity test (crates/orch-engine/tests/intake_parity.rs).

Builds seeded intake runs and prints, as JSON, each with the frozen reference's answer:
- ``intake`` on card files (parsed by ``parse_cards``, a few then changed past its checks),
  a goal, stored cards of the repo, lineages and sometimes main's file list: every refusal
  (code, card, Korean message), or the accepted cards, their notes, the new lineages and
  the order ids were asked for;
- ``base_tree_problems`` and ``provided_paths`` on single cards;
- the test-file classification of ``orch.checks`` on paths, with and without test roots.

Usage: python3 -I intake_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys
from dataclasses import replace

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import cards as c  # noqa: E402
from orch import checks, ids  # noqa: E402
from orch.model import Card, CardSpec, CardState, Effect, Goal, GoalState  # noqa: E402

rng = random.Random(20261216)

SRC = [
    "src/a/**",
    "src/b/**",
    "src/a/x.py",
    "src/c/",
    "lib/util.py",
    "src/**",
    "**/*.py",
    "web/app.ts",
    "pkg/mod/",
    "src/A/**",
]
ODD = [
    "docs/contracts/api.json",
    ".github/workflows/ci.yml",
    "conftest.py",
    "statistics.py",
    "src/json.py",
    "src/asyncio/",
    "pytest.ini",
    "pyproject.toml",
    "package.json",
    "policy.toml",
    "lib/routes.toml",
    "mod.pth",
    "pkg/x.cpython-312.so",
    "tests/test_x.py",
    "pkg/tests/",
    "src/pkg/test_util.py",
    "x/*_test.go",
    "app/__tests__/**",
    ".orch/runner.toml",
    "CLAUDE.md",
    "docs/**",
    ".gitattributes",
    "tests/**/test_*.py",
    "web/*.spec.ts",
    "data/cases.spec.json",
    "pytest.py",
    "src/hypothesis/",
    "docs/decisions/d1.md",
]
ACC_ROOTS = ["tests/acceptance/a", "tests/acceptance/b", "tests/acceptance/c", "tests/acc", "tests"]
TEST_IDS = [
    "test_rank",
    "test_empty",
    "tests/acceptance/a/test_a.py::test_rank",
    "tests/acceptance/a/test_a.py::test_rank[1]",
    "tests/acceptance/a/test_a.py::test_rank[2-x]",
    "tests/acceptance/b/test_b.py::Suite::test_b",
    "test_b",
    "Suite::test_b",
    "tests/e2e/test_full.py::test_flow",
]
TREE = [
    "src/a/x.py",
    "src/a/y.py",
    "src/b/z.py",
    "lib/util.py",
    "calc.py",
    "README.md",
    "tests/test_x.py",
    "tests/acceptance/a/test_a.py",
    "docs/guide.md",
    "web/app.ts",
    "statistics.py",
    "src/pkg/__init__.py",
    "pkg/mod/m.py",
    "data/in.csv",
]
MISSING = ["missing.md", "docs/", "src/*.py", "gen/out.py"]
CLOSED = [GoalState.DONE, GoalState.CANCELLED]
ODD_EFFECTS = [[], [Effect.SE0], [Effect.SE0, Effect.SE1, Effect.SE2]]
WORDS = [
    "Fix",
    "the",
    "rank",
    "order",
    "in",
    "and",
    "calc.py\uc5d0",
    "./lib/util.py",
    "src/a/x.py.",
    "README.md",
]


def crit(*argv: str, **expect: int) -> dict:
    out: dict = {"runner": "pytest", "argv": list(argv)}
    if expect:
        out["expect"] = expect
    return out


def instructions() -> str:
    words = rng.choices(WORDS + TREE, k=rng.randint(1, 12))
    return " ".join(words)


def some(pool: list[str], lo: int, hi: int) -> list[str]:
    return list(dict.fromkeys(rng.choice(pool) for _ in range(rng.randint(lo, hi))))


def acc_path() -> str:
    root = rng.choice(ACC_ROOTS)
    return rng.choice([f"{root}/**", f"{root}/", f"{root}/test_a.py", f"{root}/sub/**"])


def card_file(stored_refs: list[str]) -> list[dict]:
    """A plan of build cards with their test cards, maybe chore and plan cards, and an e2e card.

    ``noise`` sets how often a field strays from a plan intake would take, so some runs
    pass and the rest reach each refusal."""
    noise = rng.choice([0.0, 0.0, 0.0, 0.05, 0.15, 0.4])

    def odd(p: float = 1.0) -> bool:
        return rng.random() < noise * p

    out: list[dict] = []
    tests: list[dict] = []
    for i in range(rng.randint(0, 3)):
        root = f"tests/acceptance/{'abcd'[i]}" if not odd() else rng.choice(ACC_ROOTS)
        t = {
            "slug": f"t{i}",
            "kind": "test",
            "title": "acceptance",
            "instructions": instructions(),
            "owns_paths": [f"{root}/**"],
            "done_criteria": [crit("pytest", "tests", "-q")],
            "_root": root,
            "_paths": [],
        }
        if odd(2):
            own = [rng.choice([f"{root}/own/**", f"{root}/", acc_path()])]
            t["acceptance"] = {"card": rng.choice(["", f"t{i}"]), "paths": own, "test_ids": []}
            if rng.random() < 0.6:
                t["acceptance"]["test_ids"] = some(TEST_IDS, 1, 3)
        if odd():
            t["owns_paths"] = some([acc_path() for _ in range(3)] + SRC, 1, 2)
        tests.append(t)
        out.append(t)
    for i in range(max(rng.randint(0, 4), len(tests))):
        if tests and not odd():
            t = tests[i] if i < len(tests) else rng.choice(tests)
            target = t["slug"]
            r = t["_root"]
            paths = [rng.choice([f"{r}/test_b{i}.py", f"{r}/b{i}/**", f"{r}/b{i}/"])]
            if not odd():
                t["_paths"].extend(paths)
        else:
            target = rng.choice([t["slug"] for t in tests] + stored_refs + ["nope", "e2e", f"b{i}", "c0"])
            paths = some([acc_path() for _ in range(3)], 1, 2)
        owns = [f"src/m{i}/**"] if not odd() else some(SRC + ODD, 1, 2)
        if rng.random() < 0.15:
            owns.append(rng.choice(["lib/util.py", "web/app.ts", "pkg/mod/", "src/m0/x.py"]))
        ids_ = [f"test_b{i}"] if not odd() else some(TEST_IDS, 1, 3)
        out.append(
            {
                "slug": f"b{i}",
                "kind": "build",
                "title": "build",
                "instructions": instructions(),
                "owns_paths": owns,
                "acceptance": {"card": target, "paths": paths, "test_ids": ids_},
                "done_criteria": [crit("pytest", "tests", "-q", tests_min=1)],
            }
        )
    for t in tests:
        if t["_paths"] and not (t.get("acceptance") and rng.random() < 0.5):
            t["owns_paths"] = list(dict.fromkeys(t["_paths"]))
        if t.get("acceptance"):
            t["owns_paths"] = list(dict.fromkeys(t["owns_paths"] + t["acceptance"]["paths"]))
        del t["_root"], t["_paths"]
    for i in range(rng.choice([0, 0, 0, 1, 2])):
        out.append(
            {
                "slug": f"c{i}",
                "kind": "chore",
                "title": "chore",
                "instructions": instructions(),
                "owns_paths": [f"docs/c{i}.md"] if not odd() else some(SRC + ODD, 1, 2),
            }
        )
    for i in range(rng.choice([0, 0, 0, 1])):
        out.append(
            {
                "slug": f"p{i}",
                "kind": "plan",
                "title": "plan",
                "instructions": instructions(),
                "owns_paths": some(SRC + ODD + [acc_path()], 1, 3),
                "size_planned": rng.choice(["trivial", "small", "standard", "large"]),
            }
        )
    for i in range(rng.choice([1] * 8 + [0, 2])):
        out.append(
            {
                "slug": "e2e" if i == 0 else f"e2e{i}",
                "kind": "test",
                "end_to_end": True,
                "title": "e2e",
                "instructions": instructions(),
                "owns_paths": ["tests/e2e/**"],
                "acceptance": {"paths": ["tests/e2e/**"], "test_ids": ["test_full_flow"]},
                "done_criteria": [crit("python3", "-m", "pytest", "tests/e2e")],
            }
        )
    slugs = [o["slug"] for o in out]
    for k, o in enumerate(out):
        if rng.random() < 0.25:
            # Mostly earlier cards, so most orders have no ring.
            pool = slugs[:k] + stored_refs if not odd() else slugs + stored_refs + ["nope"]
            if pool:
                o["depends_on"] = some(pool, 1, 2)
        if odd(0.3) or rng.random() < 0.01:
            o["effect_request"] = rng.choice(["SE0", "SE2", "SE3", "SE4"])
        if rng.random() < 0.01 or odd(0.1):
            o["untrusted_inputs"] = True
        if rng.random() < 0.15:
            pool = TREE if not odd() else TREE + SRC + MISSING
            o["context_files"] = some(pool, 1, 3)
    if rng.random() < 0.5:
        rng.shuffle(out)
    return out


def stored_cards(goal: Goal) -> list[Card]:
    out: list[Card] = []
    states = list(CardState)
    for n in range(rng.choice([0, 0, 1, 2, 4])):
        kind = rng.choice(["build", "test", "test", "chore"])
        cid = ids.format_id(ids.Kind.CARD, n + 1)
        earlier = [ids.format_id(ids.Kind.CARD, k + 1) for k in range(n)]
        acc = None
        if kind == "test":
            acc = c.Acceptance(card=cid, paths=(acc_path(),), test_ids=tuple(some(TEST_IDS, 0, 2)))
        elif kind == "build":
            tref = rng.choice([ids.format_id(ids.Kind.CARD, k + 1) for k in range(n + 1)] + ["C00099"])
            acc = c.Acceptance(card=tref, paths=(acc_path(),), test_ids=tuple(some(TEST_IDS, 1, 2)))
        spec = CardSpec(
            slug=rng.choice([f"s{n}"] * 6 + ["t0", "b0"]),
            kind=c.CardKind(kind),
            title="stored",
            instructions="old",
            depends_on=tuple(some(earlier or ["C00001"], 0, 1)),
            owns_paths=tuple(some(SRC + ([acc.paths[0]] if acc else []), 1, 2)),
            acceptance=acc,
            end_to_end=kind == "test" and rng.random() < 0.15,
        )
        if spec.end_to_end:
            spec = replace(spec, acceptance=c.Acceptance(card=cid, paths=("tests/e2e/**",), test_ids=("t",)))
        out.append(
            Card(
                id=cid,
                goal_id=rng.choice([goal.id, goal.id, "G2"]),
                repo_id=rng.choice([goal.repo_id, goal.repo_id, goal.repo_id, "R2"]),
                lineage_id=f"L{rng.randint(1, 4)}",
                spec=spec,
                state=rng.choice(states),
            )
        )
    return out


def lineages() -> list[c.LineageInfo]:
    out = []
    for i in range(rng.choice([0, 0, 1, 2, 3])):
        lid = rng.choice([f"L{i + 1}", f"L{rng.randint(1, 30)}", "L0", "Lx", "L01", "L3\n", "new:1", "L1"])
        out.append(
            c.LineageInfo(
                id=lid,
                owns_paths=tuple(some(SRC + [acc_path()], 0, 2)),
                test_ids=tuple(some(TEST_IDS, 0, 2)),
                held=rng.random() < 0.3,
            )
        )
    return out


def spec_out(s: CardSpec) -> dict:
    acc = s.acceptance
    return {
        "slug": s.slug,
        "kind": s.kind.value,
        "title": s.title,
        "instructions": s.instructions,
        "depends_on": list(s.depends_on),
        "owns_paths": list(s.owns_paths),
        "acceptance": None if acc is None else [acc.card, list(acc.paths), list(acc.test_ids)],
        "done_criteria": [
            [d.runner, list(d.argv), [d.expect.tests_min, d.expect.failed, d.expect.skipped]]
            for d in s.done_criteria
        ],
        "size_planned": s.size_planned.value,
        "effect_request": s.effect_request.value,
        "untrusted_inputs": s.untrusted_inputs,
        "timeout_min": s.timeout_min,
        "context_files": list(s.context_files),
        "milestone": s.milestone,
        "artifact_out_est_gb": s.artifact_out_est_gb,
        "input_refs": list(s.input_refs),
        "end_to_end": s.end_to_end,
    }


def card_out(card: Card) -> dict:
    return {
        "id": card.id,
        "goal_id": card.goal_id,
        "repo_id": card.repo_id,
        "lineage_id": card.lineage_id,
        "spec": spec_out(card.spec),
        "state": card.state.value,
        "created_at": card.created_at,
    }


def lineage_out(li: c.LineageInfo) -> list:
    return [li.id, list(li.owns_paths), list(li.test_ids), li.held]


class Issuer:
    def __init__(self) -> None:
        self.next = {ids.Kind.CARD: rng.choice([1, 7, 100]), ids.Kind.LINEAGE: rng.choice([1, 5])}
        self.start = {k.value: v for k, v in self.next.items()}
        self.calls: list[str] = []

    def __call__(self, kind: ids.Kind) -> str:
        self.calls.append(kind.value)
        n = self.next[kind]
        self.next[kind] = n + 1
        return ids.format_id(kind, n)


def raw_change(specs: list[CardSpec]) -> list[CardSpec]:
    """Past parse_cards: what only intake's own item 1 sees."""
    r = rng.random()
    if r < 0.3:
        return []
    if r < 0.4:
        return specs * (c.MAX_CARDS // max(len(specs), 1) + 1)
    if r < 0.7 and len(specs) > 1:
        return [*specs, replace(specs[0], title="")]
    return [*specs, specs[-1]]


def intake_case() -> dict:
    goal = Goal(
        id="G1",
        repo_id="R1",
        prompt="goal",
        state=rng.choice([GoalState.ACTIVE] * 24 + [GoalState.NEEDS_CARDS, *CLOSED]),
        allowed_effects=tuple(rng.choice([[Effect.SE0, Effect.SE1]] * 20 + ODD_EFFECTS)),
    )
    stored = stored_cards(goal)
    refs = [x.id for x in stored] + [x.spec.slug for x in stored]
    for _ in range(20):
        try:
            specs = c.parse_cards(json.dumps(card_file(refs)))
            break
        except c.CardFileError:
            continue
    else:
        specs = []
    if rng.random() < 0.04:
        specs = raw_change(specs)
    lins = lineages()
    base = some(TREE, 0, len(TREE)) if rng.random() < 0.6 else None
    return run_intake(goal, stored, specs, lins, base)


def run_intake(
    goal: Goal, stored: list[Card], specs: list[CardSpec], lins: list[c.LineageInfo], base: list[str] | None
) -> dict:
    issuer = Issuer()
    now = rng.choice([0.0, 1700000000.5])
    res = c.intake(
        specs, goal=goal, existing_cards=stored, issue_id=issuer, lineages=lins, now=now, base_paths=base
    )
    return {
        "specs": [spec_out(s) for s in specs],
        "goal": [goal.id, goal.repo_id, goal.state.value, [e.value for e in goal.allowed_effects]],
        "stored": [card_out(x) for x in stored],
        "lineages": [lineage_out(li) for li in lins],
        "base": base,
        "now": now,
        "issuer": issuer.start,
        "errors": [[e.code, e.slug, e.message_ko] for e in res.errors],
        "cards": [
            {
                "card": card_out(a.card),
                "new_lineage": a.new_lineage,
                "blocked_by_hold": a.blocked_by_hold,
                "held_lineages": list(a.held_lineages),
                "also_overlapped": list(a.also_overlapped),
                "needs_r2": a.needs_r2,
                "notes": list(a.notes_ko),
            }
            for a in res.cards
        ],
        "new_lineages": [lineage_out(li) for li in res.new_lineages],
        "calls": issuer.calls,
    }


def build(slug: str, owns: list[str], test: str, paths: list[str], test_ids: list[str], **kw) -> dict:
    return {
        "slug": slug,
        "kind": "build",
        "title": "build",
        "instructions": kw.pop("instructions", "do it"),
        "owns_paths": owns,
        "acceptance": {"card": test, "paths": paths, "test_ids": test_ids},
        "done_criteria": [crit("pytest", "tests", "-q", tests_min=1)],
        **kw,
    }


def test_card(slug: str, owns: list[str], acc: dict | None = None) -> dict:
    out = {
        "slug": slug,
        "kind": "test",
        "title": "acceptance",
        "instructions": "write tests",
        "owns_paths": owns,
        "done_criteria": [crit("pytest", "tests", "-q")],
    }
    if acc is not None:
        out["acceptance"] = acc
    return out


E2E = {
    "slug": "e2e",
    "kind": "test",
    "end_to_end": True,
    "title": "e2e",
    "instructions": "flow",
    "owns_paths": ["tests/e2e/**"],
    "acceptance": {"paths": ["tests/e2e/**"], "test_ids": ["test_full_flow"]},
    "done_criteria": [crit("python3", "-m", "pytest", "tests/e2e")],
}
LINEAGE_IDS = ["L3\n", "L4", "L10", "L01", "Lx", "L0", "L2", "L12", "new:1"]


def lineage_choice_file() -> tuple[list[dict], list[c.LineageInfo]]:
    """One build and the lineages it may join: which is oldest, by test id or by path."""
    tid = rng.choice(["test_b0", "test_rank"])
    cards = [
        build("b0", ["src/m0/**"], "t0", ["tests/acceptance/a/b0/**"], [tid]),
        test_card("t0", ["tests/acceptance/a/b0/**"]),
        E2E,
    ]
    lins = []
    for lid in rng.sample(LINEAGE_IDS, rng.randint(2, 4)):
        owns = rng.choice([["src/m0/**"], ["src/**"], ["web/app.ts"], [], ["SRC/M0/x.py"]])
        tids = rng.choice([[tid], [], ["test_other"], [tid, "test_other"]])
        lins.append(
            c.LineageInfo(id=lid, owns_paths=tuple(owns), test_ids=tuple(tids), held=rng.random() < 0.3)
        )
    return cards, lins


def new_lineage_order_file() -> tuple[list[dict], list[c.LineageInfo]]:
    """A later card overlaps both an earlier card's new lineage and a stored one."""
    shared = rng.choice(["test_b0", "test_b1"])
    cards = [
        build("b0", ["src/m0/**"], "t0", ["tests/acceptance/a/b0/**"], ["test_b0"]),
        build(
            "b1",
            rng.choice([["src/m0/x.py", "lib/util.py"], ["src/m1/**"], ["src/m0/y.py"]]),
            "t0",
            ["tests/acceptance/a/b1/**"],
            [shared, "test_b1"],
            depends_on=["b0"],
        ),
        test_card("t0", ["tests/acceptance/a/b0/**", "tests/acceptance/a/b1/**"]),
        E2E,
    ]
    lins = [
        c.LineageInfo(
            id=rng.choice(["L2", "L7"]),
            owns_paths=tuple(rng.choice([["lib/util.py"], ["src/m1/**"], []])),
            test_ids=tuple(rng.choice([[], ["test_b1"]])),
            held=rng.random() < 0.2,
        )
    ]
    return cards, lins


def tree_case_file() -> tuple[list[dict], list[c.LineageInfo]]:
    """Start-tree checks: case in context globs and instruction paths, a plan card first."""
    r = rng.random()
    if r < 0.4:
        plan = {
            "slug": "p0",
            "kind": "plan",
            "title": "plan",
            "instructions": "move it",
            "owns_paths": [rng.choice(["statistics.py", "*.py", "Statistics.py", "src/**"])],
        }
        b0 = build(
            "b0",
            [rng.choice(["statistics.py", "src/json.py"])],
            "t0",
            ["tests/acceptance/a/**"],
            ["test_b0"],
            depends_on=rng.choice([["p0"], []]),
        )
        cards = [plan, b0, test_card("t0", ["tests/acceptance/a/**"]), E2E]
    else:
        owns = rng.choice([["readme.md"], ["README.md"], ["Lib/**"], ["lib/**"], ["src/m0/**"]])
        ctx = some(["SRC/A/*.py", "src/a/*.PY", "src/a/*.py", "Docs/", "docs/", "lib/Util.py"], 0, 2)
        b0 = build(
            "b0",
            owns,
            "t0",
            ["tests/acceptance/a/**"],
            ["test_b0"],
            instructions=" ".join(rng.sample(["README.md", "lib/util.py", "docs/guide.md", "fix"], 3)),
            context_files=ctx,
        )
        t_owns = rng.choice([["tests/acceptance/a/**"], ["tests/Acceptance/a/**"], ["TESTS/acceptance/a/**"]])
        cards = [b0, test_card("t0", t_owns), E2E]
    return cards, []


def own_test_ids_file() -> tuple[list[dict], list[c.LineageInfo]]:
    """A test card's own test ids against the cases build cards claim."""
    cases = [
        f"tests/acceptance/a/b0/test_r.py::test_rank[{k}]" for k in rng.sample(range(1, 9), rng.randint(1, 6))
    ]
    own_ids = rng.choice(
        [["test_rank"], ["test_rank", "test_other"], [f"t{k}" for k in range(rng.randint(1, 8))]]
    )
    own_path = rng.choice(["tests/acceptance/a/**", "tests/acceptance/a/data/**"])
    cards = [
        build("b0", ["src/m0/**"], "t0", ["tests/acceptance/a/b0/**"], cases),
        test_card(
            "t0",
            list(dict.fromkeys(["tests/acceptance/a/b0/**", own_path])),
            {"card": "t0", "paths": [own_path], "test_ids": own_ids},
        ),
        E2E,
    ]
    return cards, []


TARGETED = [lineage_choice_file, new_lineage_order_file, tree_case_file, own_test_ids_file]


def targeted_case(make) -> dict:
    goal = Goal(id="G1", repo_id="R1", prompt="goal", state=GoalState.ACTIVE)
    cards, lins = make()
    specs = c.parse_cards(json.dumps(cards))
    base = TREE + ["statistics.py"] if rng.random() < 0.3 else TREE
    return run_intake(goal, [], specs, lins, list(base))


def single_spec() -> CardSpec:
    kind = rng.choice(["build", "test", "chore", "plan"])
    depends_on = tuple(some(["C00001", "C00002", "C00003", "C00009"], 0, 2))
    owns_paths = tuple(some(SRC + ODD, 1, 3))
    acc = c.Acceptance(card="C00002", paths=(acc_path(),), test_ids=("t",)) if kind == "build" else None
    return CardSpec(
        slug="one",
        kind=c.CardKind(kind),
        title="one",
        instructions="x",
        depends_on=depends_on,
        owns_paths=owns_paths,
        acceptance=acc,
        context_files=tuple(some(TREE + SRC + [*MISSING, "lib"], 0, 7)),
    )


def tree_case() -> dict:
    spec = single_spec()
    goal = Goal(id="G1", repo_id="R1", prompt="g", state=GoalState.ACTIVE)
    stored = stored_cards(goal)
    tree = some(TREE + ["lib/a.py", "gen/out.py"], 0, 10)
    return {
        "spec": spec_out(spec),
        "stored": [card_out(x) for x in stored],
        "tree": tree,
        "problems": c.base_tree_problems(spec, tree),
        "provided": c.provided_paths(spec, stored),
    }


PATH_PARTS = [
    "src",
    "tests",
    "test",
    "Tests",
    "TEST",
    "pkg",
    "__tests__",
    "testdata",
    "unit",
    "a",
    "\u00df",
    "\u212a",
]
NAMES = [
    "test_a.py",
    "a_test.py",
    "a.test.ts",
    "a.spec.yaml",
    "a.test.ts.snap",
    "a_test.go",
    "lib.rs",
    "x.py",
    "X.PY",
    ".py",
    "README.MD",
    "notes.txt",
    "a.Spec.JS",
    "conftest.py",
    "m.pyi",
    "a.",
    "Test_A.Py",
    "a.r\u017ft",
    "README.\u017fT",
]
ROOTS = ["tests/**", "src/pkg/tests/unit/**", "tests/unit", "**/tests/**", "a/**", "TESTS/**"]


def testfile_case() -> dict:
    path = "/".join([*rng.choices(PATH_PARTS, k=rng.randint(0, 3)), rng.choice(NAMES)])
    roots = some(ROOTS, 0, 2) if rng.random() < 0.6 else []
    return {
        "path": path,
        "roots": roots,
        "is_test": checks.is_test_file(path, test_roots=roots),
        "runs": checks.runs_as_test(path),
        "language": checks.language(path),
        "doc": checks.is_doc_file(path),
    }


def main() -> None:
    out = {
        "intake": [intake_case() for _ in range(3000)]
        + [targeted_case(m) for m in TARGETED for _ in range(150)],
        "trees": [tree_case() for _ in range(1500)],
        "testfiles": [testfile_case() for _ in range(4000)],
        "constants": {
            "test_file_globs": list(checks.TEST_FILE_GLOBS),
            "runner_test_name_globs": list(checks.RUNNER_TEST_NAME_GLOBS),
            "code_suffixes": checks.CODE_SUFFIXES,
            "doc_suffixes": list(checks.DOC_SUFFIXES),
            "instruction_notes_max": c.INSTRUCTION_NOTES_MAX,
        },
    }
    json.dump(out, sys.stdout, ensure_ascii=True)


main()
