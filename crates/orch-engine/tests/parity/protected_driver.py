"""Python side of the protected-files parity test (crates/orch-engine/tests/protected_parity.rs).

Builds seeded cases (globs and paths with letters whose case folding is special, protected
file names, shadow-module paths, shadow-probe outputs, pyproject.toml and package.json
pairs) and prints, as JSON, each case with the frozen reference's answer, the reference's
constant lists, and every code point whose ``str.casefold`` differs from itself.

Usage: python3 -I protected_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys
import unicodedata

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import protected as p  # noqa: E402

rng = random.Random(20261211)

# Letters whose folding is special: sharp s (both cases), long s, Kelvin sign, Angstrom
# sign, dotted capital I, final sigma, the ff ligature.
SPECIAL = ["ß", "ẞ", "ſ", "K", "Å", "İ", "ς", "Σ", "ﬀ"]
LETTERS = ["a", "b", "A", "B", "s", "S", "k", "K", "i", ".", "ss", "SS", "ff", "å", *SPECIAL]


def seg(wild: bool) -> str:
    if wild and rng.random() < 0.2:
        return "**"
    out = ""
    for _ in range(rng.randrange(0, 4)):
        r = rng.random()
        if wild and r < 0.2:
            out += "*"
        elif wild and r < 0.3:
            out += "?"
        else:
            out += rng.choice(LETTERS)
    return out


def glob() -> str:
    g = "/".join(seg(True) for _ in range(rng.randrange(1, 5)))
    return g + "/" if rng.random() < 0.1 else g


def path() -> str:
    return "/".join(seg(False) or "a" for _ in range(rng.randrange(1, 5)))


globs = []
for _ in range(3000):
    a, b = glob(), glob()
    pth = path() if rng.random() < 0.7 else a.replace("*", "x").replace("?", "y")
    globs.append(
        {
            "path": pth,
            "a": a,
            "b": b,
            "match": p.glob_match(pth, a),
            "match_cf": p.glob_match(pth, a, casefold=True),
            "overlap": p.globs_may_overlap(a, b, casefold=False),
            "overlap_cf": p.globs_may_overlap(a, b),
            "covers": p.glob_covers(a, b),
            "covers_cf": p.glob_covers(a, b, casefold=True),
            "prefix": p.literal_prefix(a),
            "literal": p.is_literal(a),
        }
    )

NAMES = [
    "CLAUDE.md", "claude.MD", "Claude.md", "AGENTS.md", "conftest.py", "CONFTEST.PY", "policy.toml",
    "Routes.TOML", "x.snap", "x.golden", "pytest.ini", "jest.config.js", "vite.config.ts", ".babelrc",
    ".babelrc.json", "setup.cfg", "a.pth", "settings.json", "tasks.json", "Jenkinsfile", ".gitattributes",
    ".gitmodules", "nextest.toml", "main.py", "README.md", "pyproject.toml", "package.json",
    "PACKAGE.JSON", "Kube.yml", "straße.py",
]  # fmt: skip
DIRS = [
    "", "src", "tests/acc", "Tests", ".github/workflows", ".GitHub/Actions", ".claude", ".agents",
    "_agents", ".orch", "docs/contracts", "docs/decisions", "__snapshots__", "fixtures/recorded",
    "cassettes", ".config", ".devcontainer", ".vscode", ".husky", "a/b", "_agent/x", ".circleci",
]  # fmt: skip
ACC = [[], ["tests/acc/**"], ["Tests/**", "*.feature"], ["src/**"], ["**/ß*"]]
protected = []
for _ in range(1500):
    d, n = rng.choice(DIRS), rng.choice(NAMES)
    pth = f"{d}/{n}" if d else n
    acc = rng.choice(ACC)
    protected.append(
        {
            "path": pth,
            "acceptance": acc,
            "protected": p.is_protected(pth, acceptance_paths=acc),
            "control": p.is_control_file(pth),
            "pyproject": p.is_pyproject(pth),
            "package_json": p.is_package_json(pth),
        }
    )

MODULES = [
    "json.py", "JSON/__init__.py", "src/pdb.py", "src/json.py", "src/Cmd/__init__.py", "pytest.py",
    "_pytest/__init__.py", "src/pluggy.py", "statistics.py", "src/statistics.py", "cProfile.py",
    "cprofile.py", "queue.py", "foo/bar.py", "x.dist-info/RECORD", "a/B.EGG-INFO/x", "mod.PYC",
    "lib.so", "addon.node", "usercustomize.py", "mypkg/plug.py", "src/mypkg/plug/__init__.py",
    "mypkg/__init__.py", "Weird.py", "src/asyncio.py", "src/asyncio/__init__.py", "tomllib.py",
    "Keyword.py", "src/a.py", "a/b/c.py", "",
]  # fmt: skip
PLUGINS = [[], ["mypkg.plug"], ["..MyPkg..Plug.."], ["a.b.c"], ["weird"]]
SHADOWS = [None, [], ["statistics", "src/asyncio", "Weird", "a/b"], ["src/Weird", "SRC/x"]]
shadow = []
for mod in MODULES:
    for plugins in PLUGINS:
        for names in SHADOWS:
            shadow.append(
                {
                    "path": mod,
                    "plugins": plugins,
                    "names": names,
                    "shadow": p.is_shadow_module(mod, plugin_modules=plugins, shadow_names=names),
                    "stdlib": p.is_stdlib_module(mod),
                    "hijack": p.is_import_hijack(mod, plugin_modules=plugins, shadow_names=names),
                    "hijack_no_shadow": p.is_import_hijack(
                        mod, shadow=False, plugin_modules=plugins, shadow_names=names
                    ),
                }
            )

SEPS = ["\n", "\r\n", "\r", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", " ", " "]
SPACES = [" ", "\t", "  ", "\x1f", "　", "\xa0", "​"]
probes = []
for _ in range(600):
    lines = []
    for _ in range(rng.randrange(0, 8)):
        r = rng.random()
        if r < 0.6:
            cfg = rng.choice(["ini", "pyproject", "pytesttoml", "toml"])
            layout = rng.choice(["root", "src", "lib"])
            name = rng.choice(["json", "_x9", "9bad", "a-b", "x" * 101, "x" * 100, "pdb", "K"])
            sp = rng.choice(SPACES)
            words = ["IMPORTED", cfg, layout, name] + (["extra"] if rng.random() < 0.05 else [])
            lines.append(sp.join(words))
        elif r < 0.75:
            lines.append(rng.choice(["DONE", " DONE ", "\x1cDONE", "done", "DONE x"]))
        else:
            lines.append(rng.choice(["", "noise", "IMPORTED", "IMPORTED ini root"]))
    if rng.random() < 0.3:
        lines += [f"IMPORTED {c} root json" for c in ("ini", "pyproject", "pytesttoml")] + ["DONE"]
        rng.shuffle(lines)
    text = "".join(line + rng.choice(SEPS) for line in lines)
    try:
        out: object = list(p.parse_shadow_probe(text))
    except ValueError as e:
        out = str(e)
    probes.append({"text": text, "out": out})


TOML_VALUES = [
    '"-q"', '"-x"', "1", "1.0", "true", "nan", "[1, 2]", "[1.0, 2]", "2020-01-02T03:04:05Z",
    "2020-01-02T03:04:05.1234567Z", "2020-01-02T03:04:05.123456Z", "2020-01-02", "03:04:05",
    "2020-01-02T03:04:05", "{ a = 1 }", "{ a = true }",
]  # fmt: skip


def toml_doc() -> str | None:
    r = rng.random()
    if r < 0.05:
        return None
    parts = []
    if rng.random() < 0.7:
        v = rng.choice(TOML_VALUES)
        parts.append(f"[tool.pytest.ini_options]\naddopts = {v}\n")
    if rng.random() < 0.4:
        parts.append(f"[tool.coverage.run]\nbranch = {rng.choice(['true', 'false', '1', '0'])}\n")
    if rng.random() < 0.3:
        parts.append(f"[tool.black]\nline-length = {rng.choice(['88', '100'])}\n")
    if rng.random() < 0.2:
        parts.append(f'[tool.poetry.plugins.pytest11]\nx = "{rng.choice(["a", "b"])}"\n')
    if rng.random() < 0.2:
        parts.append(f'[project.entry-points.pytest11]\ny = "{rng.choice(["a", "b"])}"\n')
    if rng.random() < 0.1:
        parts.append('[project]\nentry-points = "x"\n')
    if rng.random() < 0.1:
        parts.append("tool = 3\n")
    rng.shuffle(parts)
    text = "".join(parts)
    if rng.random() < 0.08:
        text += rng.choice(["[tool", "x = ", 'y = "open', "[[a]]\n[a]\n", "a = 1\na = 2\n"])
    return text


# Integers past u64 and the float next to them, past 2**53, signed zeros and the decoder's
# constants: json.loads keeps every digit and returns one shared NaN object.
JSON_VALUES = [
    1, 1.0, True, "x", [1, 2], [1.0, 2], {"a": 1}, {"a": True}, None,
    2**64, 2**64 + 1, float(2**64), [-(2**64)], 2**53 + 1, float(2**53), 2**53, -0.0, 0,
    float("nan"), [float("nan")], float("inf"), -float("inf"),
]  # fmt: skip


def json_doc() -> str | None:
    if rng.random() < 0.05:
        return None
    obj: dict[str, object] = {}
    for key in ("jest", "babel", "name"):
        if rng.random() < 0.6:
            obj[key] = rng.choice(JSON_VALUES)
    text = json.dumps(obj, separators=rng.choice([(",", ":"), (", ", ": ")]))
    r = rng.random()
    if r < 0.05:
        text = "﻿" + text
    elif r < 0.08:
        text = "﻿﻿" + text
    elif r < 0.12:
        text = rng.choice(["[1]", "3", "{", '{"jest": 1,}', ""])
    elif r < 0.15:
        text = '{"jest": 1, "jest": 2}'
    elif r < 0.17:
        text = rng.choice(['{"jest": -0, "name": 1}', '{"jest": [NaN, 1], "jest": 2}', '{"babel": -Infinity}'])
    return text


def enc(text: str | None, utf8_sig: bool) -> str | None:
    """Hex of the bytes; now and then invalid UTF-8 or an encoded byte-order mark."""
    if text is None:
        return None
    data = text.encode("utf-8")
    r = rng.random()
    if r < 0.03:
        data += b"\xff"
    elif utf8_sig and r < 0.08:
        data = b"\xef\xbb\xbf" + data
    return data.hex()


def dec(h: str | None) -> bytes | None:
    return None if h is None else bytes.fromhex(h)


pairs = []
for _ in range(1500):
    old, new = toml_doc(), toml_doc()
    if rng.random() < 0.2:
        new = old
    oh, nh = enc(old, False), enc(new, False)
    pairs.append({"kind": "pyproject", "old": oh, "new": nh,
                  "change": p.pyproject_protected_change(dec(oh), dec(nh))})  # fmt: skip
for _ in range(1500):
    old, new = json_doc(), json_doc()
    if rng.random() < 0.2:
        new = old
    oh, nh = enc(old, True), enc(new, True)
    pairs.append({"kind": "package_json", "old": oh, "new": nh,
                  "change": p.package_json_protected_change(dec(oh), dec(nh))})  # fmt: skip

folds = {}
for cp in range(0x110000):
    if 0xD800 <= cp < 0xE000:
        continue
    f = chr(cp).casefold()
    if f != chr(cp):
        folds[cp] = f
# Unassigned code points as [first, last] ranges.
unassigned: list[list[int]] = []
for cp in range(0x110000):
    if unicodedata.category(chr(cp)) == "Cn":
        if unassigned and unassigned[-1][1] == cp - 1:
            unassigned[-1][1] = cp
        else:
            unassigned.append([cp, cp])

consts = {
    name: list(getattr(p, name))
    for name in (
        "CONTROL_GLOBS", "TEST_CONFIG_GLOBS", "SNAPSHOT_GLOBS", "CONTRACT_GLOBS", "DECISION_GLOBS",
        "CI_GLOBS", "GIT_META_GLOBS", "AGENT_CONFIG_GLOBS", "RUNNER_GLOBS", "PACKAGE_JSON_TEST_KEYS",
    )
}  # fmt: skip
consts["HIJACK_NAMES"] = sorted(p._HIJACK_NAMES)
consts["HIJACK_SUFFIXES"] = list(p._HIJACK_SUFFIXES)
consts["HIJACK_DIR_SUFFIXES"] = list(p._HIJACK_DIR_SUFFIXES)
consts["RUNNER_MODULES"] = sorted(p._RUNNER_MODULES)
consts["ROOT_STDLIB_SHADOWS"] = sorted(p._ROOT_STDLIB_SHADOWS)
consts["SRC_STDLIB_SHADOWS"] = sorted(p._SRC_STDLIB_SHADOWS)
consts["STDLIB_312"] = sorted(p._STDLIB_312)
consts["BUILTIN_SHADOW_NAMES"] = list(p.BUILTIN_SHADOW_NAMES)
consts["REASONS"] = list(p.REASON_KO)
consts["PROTECTED"] = [list(x) for x in p.PROTECTED]
consts["PROTECTED_GLOBS_ACC"] = [list(x) for x in p.protected_globs(acceptance_paths=["tests/acc/**", "x"])]

json.dump(
    {
        "unicode": unicodedata.unidata_version,
        "globs": globs,
        "protected": protected,
        "shadow": shadow,
        "probes": probes,
        "pairs": pairs,
        "folds": folds,
        "unassigned": unassigned,
        "consts": consts,
        "probe_script": p.SHADOW_PROBE_SCRIPT,
        "probe_done": p.SHADOW_PROBE_DONE,
    },
    sys.stdout,
)
