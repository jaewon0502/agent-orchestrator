"""Python side of the card file parity test (crates/orch-engine/tests/cards_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- whole card files through ``parse_cards``: the specs, every refusal (code, card, Korean
  message), or the exception the reference raised;
- ``refused_flag`` on argv entries, ``path_problem`` on paths, ``runner_for`` and
  ``placement_problem`` on effect classes;
- the constants both sides must share.

Card files are built from objects with ``json.dumps`` and then, for some, changed as text
(cut short, a key written twice, a trailing comma, a constant, a huge integer), so the
reader's refusals are covered too. No case holds a lone surrogate or nests near the
recursion limit: those are the two places the port refuses on purpose (see cards.rs).

Usage: python3 -I cards_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import cards as c  # noqa: E402
from orch.model import CardKind, CardSpec, Effect, Runner  # noqa: E402

rng = random.Random(20261215)
I64 = (-(2**63), 2**63 - 1)
#: A clean file draws only good values, so accepted specs get compared field by field too.
CLEAN = False


def bad(p: float) -> bool:
    return not CLEAN and rng.random() < p


def clamp(v: int) -> int:
    return max(I64[0], min(I64[1], v))


def pick(good: list, bad: list, p_bad: float = 0.12):
    return rng.choice(bad) if not CLEAN and rng.random() < p_bad else rng.choice(good)


SLUGS_GOOD = ["a1", "build-x", "t.1", "X_2", "c" * 64, "abc\n", "C0001", "G0", "plan_9"]
SLUGS_BAD = ["C00001", "G7", "C00001\n", "-a", "", "a b", "x" * 65, "\u00fcn\u00ef", 5, None, "abc\n\n"]
KINDS_BAD = ["Build", "", 3, None, "review"]
TEXT_GOOD = ["Do it", "Fix the parser", "caf\u00e9 ok", "emoji \U0001f600\u200d\u2642", "a\u200cb"]
TEXT_BAD = [
    "",
    "   ",
    "\u3000",
    "x" * 201,
    "tab\tin",
    "nl\nin",
    "bidi \u202e",
    "zw\u200b",
    "soft\u00ad",
    "tag\U000e0041",
    "del\x7f",
    "nel\x85",
    "key AKIAIOSFODNN7EXAMPLE",
    3,
    None,
]
INSTR_BAD = [*TEXT_BAD, "x" * 20001, "cr\r\nlf", "fs\x1c"]
PATHS_GOOD = ["src/a.py", "src/", "tests/**", "docs/x.md", "pkg/mod/", "a.txt", "lib/*.rs"]
PATHS_BAD = [
    "/abs",
    "~/x",
    "C:x",
    "a\\b",
    "a//b",
    "./a",
    "a/../b",
    "a/.git/x",
    ".GIT/x",
    " a",
    "a ",
    "",
    "   ",
    "x" * 401,
    "a/\u200bb",
    "a/\tb",
    "a/.Git",
    "a/./",
    "\u00a0a",
    "\x1ca",
    "a\x1f",
    "a\x85",
]
RUNNERS = ["pytest", "vitest", "jest", "go", "cargo"]
RUNNERS_BAD = ["unittest", "Pytest", "", 5, None]
ARGVS = {
    "pytest": [
        ["pytest"],
        ["pytest", "-q", "tests"],
        ["python", "-m", "pytest", "tests"],
        ["python3", "-m", "pytest", "-x"],
        ["py.test", "-k", "test_a"],
        ["pytest", "-p", "no:cacheprovider"],
        ["pytest", "-pno:x"],
    ],
    "vitest": [["vitest", "run"], ["npx", "vitest", "run"], ["vitest", "--run"]],
    "jest": [["jest", "--ci"], ["npx", "jest", "-i"]],
    "go": [["gotestsum", "--", "./..."], ["gotestsum", "--format", "dots", "--", "./pkg"]],
    "cargo": [["cargo", "nextest", "run"]],
}
EXTRA_ARGS = [
    "-p",
    "xdist",
    "-pfoo",
    "-c",
    "x.ini",
    "-o",
    "a=b",
    "-kfoo",
    "-Wcoo",
    "-wxpo",
    "-vp",
    "-vc",
    "-x",
    "--junitxml=x.xml",
    "--junit-xml",
    "--rootdir=.",
    "--reruns",
    "3",
    "tests/../x",
    "/abs/test",
    "--maxfail=1",
    "--x=~/a",
    "-u",
    "-cu",
    "-\u00e9u",
    "-c\u2160",
    "--reporter=junit",
    "--Update",
    "-P",
    "-Zx",
    "-json",
    "-exec",
    "--Config",
    "--JUNITXML=a",
    "--watch",
    "--outputFile=x",
    "-",
    "--",
    "--inline-snapshot=fix",
    "--message-format=json",
    "-v",
    "",
    "a=b/../c",
]
ARGVS_BAD = [
    [],
    ["bash", "-c", "pytest"],
    ["/bin/sh"],
    ["x/env", "pytest"],
    ["pytest", "a\x00b"],
    ["pytest", *["x"] * 64],
    ["pytest", "x" * 1001],
    ["go", "test", "./..."],
    ["cargo", "test"],
    ["npx", "mocha"],
    "pytest -q",
    ["pytest", 3],
]
EXPECTS = [
    None,
    {},
    {"tests_min": 2, "failed": 0, "skipped": 0},
    {"tests_min": 3},
]
EXPECTS_BAD = [
    {"tests_min": 0},
    {"failed": 1},
    {"skipped": 1},
    {"tests_min": -1},
    {"tests_min": "1"},
    {"tests_min": 1.0},
    {"bogus": 1},
    "null",
    [],
    {"tests_min": 10**20},
    {"skipped": True},
    {"failed": -(10**25), "skipped": 2},
]


def criterion() -> object:
    if bad(0.05):
        return rng.choice(["x", 3, None, []])
    runner = pick(RUNNERS[:-1] if CLEAN else RUNNERS, RUNNERS_BAD, 0.06)
    if bad(0.12):
        argv = rng.choice(ARGVS_BAD)
    else:
        argv = list(rng.choice(ARGVS.get(runner, ARGVS["pytest"])))
        if not CLEAN and rng.random() < 0.35:
            argv += rng.sample(EXTRA_ARGS, rng.randint(1, 3))
    out: dict = {"runner": runner, "argv": argv}
    exp = pick(EXPECTS, EXPECTS_BAD, 0.15)
    if exp == "null":
        out["expect"] = None
    elif exp is not None:
        out["expect"] = exp
    if bad(0.04):
        out["shell"] = True
    if bad(0.03):
        del out["runner"]
    return out


def path_list(p_bad: float = 0.1) -> object:
    if bad(0.03):
        return rng.choice(["src/", 5, [1], None])
    n = rng.choice([1, 1, 2, 3] if CLEAN else [0, 1, 1, 2, 3])
    out = [pick(PATHS_GOOD, PATHS_BAD, p_bad) for _ in range(n)]
    if CLEAN:
        out = list(dict.fromkeys(p + "**" if p.endswith("/") else p for p in out))
    if bad(0.05) and out:
        out.append(out[0])
    if bad(0.02):
        out = [f"p{i}.txt" for i in range(65)]
    return out


def card(i: int, slugs: list[str]) -> object:
    if bad(0.02):
        return rng.choice([5, "card", [], None])
    slug = pick(SLUGS_GOOD + [f"card-{i}"] * 6, SLUGS_BAD, 0.08)
    kind = pick(["build", "test", "plan", "chore"], KINDS_BAD, 0.04)
    obj: dict = {
        "slug": slug,
        "kind": kind,
        "title": pick(TEXT_GOOD, TEXT_BAD, 0.1),
        "instructions": pick([*TEXT_GOOD, "line one\nline two\tok\r\n"], INSTR_BAD, 0.08),
    }
    if kind != "plan" or rng.random() < 0.3:
        obj["owns_paths"] = path_list()
    if rng.random() < 0.3 and slugs:
        deps = rng.sample(slugs, min(len(slugs), rng.randint(1, 2)))
        obj["depends_on"] = deps if CLEAN else rng.choice([deps, deps + deps[:1], [""], [3], "a", deps])
    if kind in ("build", "test") or rng.random() < 0.08:
        acc: dict = {}
        if kind == "build" or (not CLEAN and rng.random() < 0.2):
            others = [x for x in slugs if x != slug] or ["t-x"]
            acc["card"] = (
                rng.choice(others) if CLEAN else rng.choice([*slugs, "t-x", "", slug, 3, None, ["x"]])
            )
        if kind == "test" and rng.random() < 0.2:
            acc["card"] = slug
        acc["paths"] = path_list(0.06)
        good_tids = [["tests/test_a.py::test_a"], ["t1", "t2"]]
        tids = rng.choice(good_tids if CLEAN else [*good_tids, [], [" "], ["\u200e"], ["ok", 3], "t"])
        acc["test_ids"] = tids
        if bad(0.04):
            acc["extra"] = 1
        if bad(0.03):
            del acc["paths"]
        obj["acceptance"] = acc if not bad(0.03) else rng.choice([[], "acc", None, 0])
    if kind in ("build", "test") or rng.random() < 0.4:
        n = rng.choice([1, 1, 1, 2] if CLEAN else [1, 1, 1, 2, 0])
        obj["done_criteria"] = [criterion() for _ in range(n)] if not bad(0.03) else {"x": 1}
    if rng.random() < 0.3:
        obj["size_planned"] = pick(["trivial", "small", "standard", "large"], ["huge", None, 1])
    if rng.random() < 0.3:
        obj["effect_request"] = pick(["SE0", "SE1", "SE2", "SE3", "SE4"], ["se1", "SE5", None])
    if rng.random() < 0.15:
        obj["untrusted_inputs"] = pick([True, False], [1, "yes", None])
    if rng.random() < 0.06:
        obj["end_to_end"] = pick([True, False], [1, None])
    if rng.random() < 0.3:
        obj["timeout_min"] = pick([45, 1, 720, 90], [0, 721, 45.0, True, "45", 10**30, -5, None, -(10**30)])
    if rng.random() < 0.15:
        obj["context_files"] = path_list()
    if rng.random() < 0.1:
        obj["milestone"] = pick(["m1", "release 2"], ["", "  ", 3, None])
    if rng.random() < 0.12:
        obj["artifact_out_est_gb"] = pick(
            [1, 1.5, 0, 0.0, -0.0, 10**20], [-1, True, "1", 1e300 * 10, 10**400, None]
        )
    if rng.random() < 0.1:
        refs = [["https://x"], ["ok", "ok"]]
        obj["input_refs"] = rng.choice(refs if CLEAN else [*refs, [" "], ["a\u2066b"], [5]])
    if bad(0.05):
        obj[rng.choice(["foo", "Slug", "notes"])] = 1
    if bad(0.05):
        obj[rng.choice(["state", "id", "model", "runner", "goal_id"])] = "x"
    if bad(0.04):
        del obj[rng.choice(["slug", "kind", "title", "instructions"])]
    if bad(0.03):
        obj["deep"] = json.loads("[" * 40 + "]" * 40)
    keys = list(obj)
    if rng.random() < 0.3:
        rng.shuffle(keys)
    return {k: obj[k] for k in keys}


def card_file() -> str:
    global CLEAN
    CLEAN = rng.random() < 0.4
    n = rng.choice([1, 1, 2, 2, 3, 4])
    slugs: list[str] = []
    cards = []
    for i in range(n):
        cd = card(i, slugs)
        cards.append(cd)
        if isinstance(cd, dict) and isinstance(cd.get("slug"), str):
            slugs.append(cd["slug"])
    if bad(0.05) and len(cards) > 1 and isinstance(cards[0], dict):
        cards.append(dict(cards[0]))
    shape = rng.random()
    if shape < 0.2:
        data: object = {"cards": cards}
    elif shape < 0.23 and not CLEAN:
        data = rng.choice([{"cards": cards, "x": 1}, {"Cards": cards}, [], {}, 5, "s", None, {"cards": 5}])
    elif shape < 0.24 and not CLEAN:
        data = [cards[0]] * 201
    else:
        data = cards
    text = json.dumps(data, ensure_ascii=rng.random() < 0.6, indent=rng.choice([None, None, 2]))
    return text if CLEAN else mutate(text)


def mutate(text: str) -> str:
    r = rng.random()
    if r < 0.03:
        return text[: rng.randint(0, len(text))]
    if r < 0.06 and '"title": ' in text:
        return text.replace('"title": ', '"title": "dup", "title": ', 1)
    if r < 0.07 and '"expect": {' in text:
        return text.replace('"expect": {', '"expect": {"failed": 0, "failed": 0, ', 1)
    if r < 0.08 and "]" in text:
        i = text.rindex("]")
        return text[:i] + ", " + text[i:]
    if r < 0.09 and '"timeout_min": ' in text:
        k = rng.choice(
            ["NaN", "Infinity", "-Infinity", "1" * 4301, "1" * 4300, "045", "1.", "-", "4.5e1", "1E400"]
        )
        return text.replace('"timeout_min": ', f'"timeout_min": {k}, "_": ', 1)
    if r < 0.10 and '"title": "' in text:
        return text.replace('"title": "', '"title": "' + rng.choice("\x01\x1f\x1c\x7f\x85"), 1)
    if r < 0.11:
        return (
            rng.choice(["\ufeff", " \n\t", "\r\n", "\x0b", "\x0c", "\u00a0", "\u2028"])
            + text
            + rng.choice(["", " ", "\n", " x", "[]"])
        )
    if r < 0.12 and '"slug": "' in text:
        return text.replace('"slug": "', '"slug": "\\q', 1)
    if r < 0.13 and '"title": "' in text:
        return text.replace('"title": "', '"title": "\\ud83d\\ude00\\u00e9\\/\\b', 1)
    if r < 0.14 and '"kind": ' in text:
        return text.replace('"kind": ', '"kind": {"a": 1, "a": 2, ', 1)
    if r < 0.15 and "}" in text:
        i = text.rindex("}")
        return text[:i] + ", " + text[i:]
    return text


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
            [
                d.runner,
                list(d.argv),
                [clamp(d.expect.tests_min), clamp(d.expect.failed), clamp(d.expect.skipped)],
            ]
            for d in s.done_criteria
        ],
        "size_planned": s.size_planned.value,
        "effect_request": s.effect_request.value,
        "untrusted_inputs": s.untrusted_inputs,
        "timeout_min": clamp(s.timeout_min),
        "context_files": list(s.context_files),
        "milestone": s.milestone,
        "artifact_out_est_gb": s.artifact_out_est_gb,
        "input_refs": list(s.input_refs),
        "end_to_end": s.end_to_end,
    }


def run_file(text: str) -> dict:
    try:
        specs = c.parse_cards(text)
    except c.CardFileError as e:
        return {"text": text, "errors": [[x.code, x.slug, x.message_ko] for x in e.errors]}
    except Exception as e:  # noqa: BLE001 (the reference's own crash is the answer)
        return {"text": text, "crash": type(e).__name__}
    return {"text": text, "specs": [spec_out(s) for s in specs]}


files = [run_file(card_file()) for _ in range(6000)]

# ---------------------------------------------------------------------------
# Small rules

flags = []
for _ in range(4000):
    runner = rng.choice([*RUNNERS, "go"])
    argv = [rng.choice(ARGVS.get(runner, ARGVS["pytest"]))[0]]
    argv += rng.sample(EXTRA_ARGS, rng.randint(1, 3))
    i = rng.randrange(1, len(argv))
    flags.append({"runner": runner, "argv": argv, "index": i, "out": c.refused_flag(runner, argv, i)})
# Jest and Vitest -c and -u with a value (after "=" or attached), inside a short cluster or
# with two dashes, which the engine refuses where the reference does not, and nearby forms
# both allow.
for runner in ("vitest", "jest"):
    for arg in [
        *["-c=x.js", "-u=all", "-cx.js", "-c./x.js", "-xc=x.js", "-t5c", "-=c", "-cu", "-t=uc", "-w4"],
        *["--c", "--c=x.js", "--u", "--ci", "--cache"],
    ]:
        argv = [runner, arg]
        flags.append({"runner": runner, "argv": argv, "index": 1, "out": c.refused_flag(runner, argv, 1)})

paths = [{"path": p, "out": c.path_problem(p)} for p in PATHS_GOOD + PATHS_BAD]
for _ in range(1500):
    parts = [
        rng.choice(["a", "src", "..", ".", "", ".git", ".GIT", "x y", " ", "b\\c", "\u202e", "*", "**"])
        for _ in range(rng.randint(1, 4))
    ]
    p = "/".join(parts) + rng.choice(["", "/", "//"])
    p = rng.choice(["", "/", "~", "C:", " "]) + p if rng.random() < 0.15 else p
    paths.append({"path": p, "out": c.path_problem(p)})

placements = []
runner_sets = [[Runner.R1], [Runner.R1, Runner.R2], [], [Runner.R2], [Runner.R0, Runner.R3]]
for eff in Effect:
    for untrusted in (False, True):
        for rs in runner_sets:
            spec = CardSpec(slug="a", kind=CardKind.BUILD, title="t", instructions="i")
            spec = CardSpec(**{**spec.__dict__, "effect_request": eff, "untrusted_inputs": untrusted})
            placements.append(
                {
                    "effect": eff.value,
                    "untrusted": untrusted,
                    "runners": [r.value for r in rs],
                    "need": c.runner_for(spec).value,
                    "out": c.placement_problem(spec, frozenset(rs)),
                }
            )

constants = {
    "codes": sorted(v for k, v in vars(c).items() if k.startswith("E_") and isinstance(v, str)),
    "prefixes": {k: [list(p) for p in v] for k, v in c.RUNNER_PREFIXES.items()},
    "limits": [
        c.TIMEOUT_MIN,
        c.TIMEOUT_MAX,
        c.MAX_CARDS,
        c.TITLE_MAX,
        c.INSTRUCTIONS_MAX,
        c.LIST_MAX,
        c.ARGV_MAX,
        c.ARG_MAX_CHARS,
        c.PATH_MAX_CHARS,
    ],
    "worker_runners": sorted(r.value for r in c.WORKER_RUNNERS),
}

json.dump(
    {
        "python": list(sys.version_info[:2]),
        "files": files,
        "flags": flags,
        "paths": paths,
        "placements": placements,
        "constants": constants,
    },
    sys.stdout,
    ensure_ascii=True,
)
