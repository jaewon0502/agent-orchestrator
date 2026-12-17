"""Python side of the acceptance parity test (crates/orch-engine/tests/acceptance_parity.rs).

Builds seeded inputs and prints, as JSON, each with the frozen reference's answer:
- ``gitops.path_matches`` and ``gitops.matches_any`` on paths and globs, bad globs too;
- ``acceptance.pin_ref`` on ids, ``Pin.hashes_record`` and ``acceptance.narrow``;
- ``acceptance.verify_hashes`` on tree listings and file hashes (git faked: the listing and
  the hashes are given, and the globs the hashes were asked for are logged).

Usage: python3 -I acceptance_driver.py <repository>/src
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

from orch import acceptance as acc  # noqa: E402
from orch import gitops  # noqa: E402

rng = random.Random(20261218)

SEGS = ["a", "b", "tests", "acc", "x.py", "test_a.py", "A", ".hidden", "a.b", "", "x y", "\n", "t\u00e9st"]
GSEGS = ["a", "b", "tests", "*", "**", "?", "*.py", "test_*", "a*b", "a**b", "x?y", "A", "\n", "***"]
BADSEGS = [".", "..", ""]


def some(pool: list, lo: int, hi: int) -> list:
    return [rng.choice(pool) for _ in range(rng.randint(lo, hi))]


def path() -> str:
    return "/".join(some(SEGS, 1, 4))


def glob() -> str:
    segs = some(GSEGS, 1, 4)
    if rng.random() < 0.12:
        segs.insert(rng.randint(0, len(segs)), rng.choice(BADSEGS))
    g = "/".join(segs)
    r = rng.random()
    if r < 0.1:
        g += "/"
    elif r < 0.13:
        g = "/" + g
    return g


def fill(g: str) -> str:
    """A path the glob should match, then sometimes changed by one character."""
    if g.endswith("/"):
        g += "**"
    out = []
    for part in g.split("/"):
        if part == "**":
            out += some(SEGS[:8], 0, 2)
            continue
        seg = ""
        for ch in part:
            if ch == "*":
                seg += "".join(some(["x", "", "y.z", "*"], 0, 2))
            elif ch == "?":
                seg += rng.choice(["q", "/", "", "\n", "?"])
            else:
                seg += ch
        out.append(seg)
    p = "/".join(out)
    if p and rng.random() < 0.2:
        i = rng.randrange(len(p))
        p = p[:i] + rng.choice(["", "/", "x", p[i].upper()]) + p[i + 1 :]
    return p


def err_out(e: ValueError, g: str) -> list:
    msg = str(e)
    if msg == f"glob must be repo-relative: {g!r}":
        return ["not_relative", g]
    full = g + "**" if g.endswith("/") else g
    assert msg == f"bad glob segment in {full!r}", msg
    return ["bad_segment", full]


def match_case() -> dict:
    g = glob()
    p = fill(g) if rng.random() < 0.6 else path()
    try:
        got = gitops.path_matches(p, g)
    except ValueError as e:
        got = {"error": err_out(e, g)}
    return {"path": p, "glob": g, "got": got}


def any_case() -> dict:
    gs = [glob() for _ in range(rng.randint(0, 4))]
    p = fill(rng.choice(gs)) if gs and rng.random() < 0.6 else path()
    try:
        got = gitops.matches_any(p, gs)
    except ValueError as e:
        bad = next(g for g in gs if str(e).endswith(repr(g)) or str(e).endswith(repr(g + "**")))
        got = {"error": err_out(e, bad)}
    return {"path": p, "globs": gs, "got": got}


IDS = [
    "C00001",
    "C12345",
    "C1",
    "C0001",
    "C00000",
    "C000001",
    "M00001",
    "C00001\n",
    "C00001\n\n",
    "",
    "c00001",
]
IDS += ["C99999999999999", "C 00001", "C00001 "]


def ref_case(cid: str) -> dict:
    try:
        got = acc.pin_ref(cid)
    except ValueError:
        got = None
    return {"id": cid, "got": got}


FILES = [
    "tests/acc/test_a.py",
    "tests/acc/test_b.py",
    "tests/acc/sub/test_c.py",
    "tests/acc/data.json",
    "tests/other/test_d.py",
    "tests/acc/sub",
    "src/a.py",
    "tests/acc/link",
]
AGLOBS = [
    "tests/acc/**",
    "tests/acc/*.py",
    "tests/acc/",
    "tests/**",
    "tests/acc/test_a.py",
    "tests/acc/sub/**",
]
BAD = ["", "/abs", "a//b", "tests/../x"]
HASHES = ["h1", "h2", "h3"]


def pin(paths: list[str]) -> acc.Pin:
    files = rng.sample(FILES, rng.randint(0, 5))
    return acc.Pin(
        card_id="C00001",
        ref="refs/orch/acceptance/C00001",
        commit="c",
        tree="t",
        paths=tuple(paths),
        file_hashes={f: rng.choice(HASHES) for f in files},
    )


def narrow_case() -> dict:
    p = pin(some(AGLOBS, 1, 2))
    paths = some(AGLOBS + BAD[:1] + BAD[2:], 0, 3)
    try:
        n = acc.narrow(p, paths)
        got = {"paths": list(n.paths), "hashes": dict(n.file_hashes), "same": n.ref == p.ref}
    except ValueError as e:
        if str(e) == "acceptance_paths is empty":
            got = {"error": ["no_paths"]}
        else:
            bad = next(g for g in paths if g in BAD)
            got = {"error": err_out(e, bad)}
    return {
        "pin": {"paths": list(p.paths), "hashes": dict(p.file_hashes)},
        "record": [list(r) for r in p.hashes_record],
        "paths": paths,
        "got": got,
    }


MODES = [
    gitops.FILE_MODE,
    gitops.FILE_MODE,
    gitops.FILE_MODE,
    gitops.EXEC_MODE,
    "120000",
    gitops.GITLINK_MODE,
]


class FakeCanonical:
    def __init__(self, entries: dict[str, str], actual: dict[str, str]) -> None:
        self.entries = entries
        self.actual = actual
        self.asked: list | None = None

    def ls_tree(self, tree: str) -> dict:
        assert tree == "t"
        return {p: SimpleNamespace(mode=m) for p, m in self.entries.items()}

    def file_hashes(self, tree: str, globs: tuple) -> dict:
        assert tree == "t"
        self.asked = list(globs)
        return dict(self.actual)


def verify_case() -> dict:
    expected = {f: rng.choice(HASHES) for f in rng.sample(FILES, rng.randint(0, 4))}
    entries = {f: rng.choice(MODES) for f in rng.sample(FILES, rng.randint(0, 7))}
    actual = {
        f: rng.choice(HASHES) for f in entries if entries[f] != gitops.GITLINK_MODE and rng.random() < 0.85
    }
    paths = None
    if rng.random() < 0.6:
        paths = some(AGLOBS + (BAD[2:3] if rng.random() < 0.1 else []), 0, 2)
    fake = FakeCanonical(entries, actual)
    try:
        got = acc.verify_hashes(fake, "t", expected, acceptance_paths=paths)
    except ValueError as e:
        got = {"error": err_out(e, BAD[2])}
    return {
        "expected": expected,
        "entries": [[p, m] for p, m in entries.items()],
        "actual": actual,
        "paths": paths,
        "asked": fake.asked,
        "got": got,
    }


def main() -> None:
    out = {
        "matches": [match_case() for _ in range(6000)],
        "any": [any_case() for _ in range(2000)],
        "refs": [ref_case(i) for i in IDS],
        "narrow": [narrow_case() for _ in range(2000)],
        "verify": [verify_case() for _ in range(3000)],
        "constants": {
            "prefix": acc.ACCEPTANCE_REF_PREFIX,
            "regular": sorted(acc.REGULAR_MODES),
            "modes": [gitops.FILE_MODE, gitops.EXEC_MODE, gitops.GITLINK_MODE],
        },
    }
    json.dump(out, sys.stdout, ensure_ascii=True)


main()
