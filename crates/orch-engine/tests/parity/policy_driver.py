"""Python side of the control schema parity test (crates/orch-engine/tests/policy_parity.rs).

Runs the frozen reference ``src/orch/control/schema.py`` and ``snapshot.py`` on seeded cases and
prints, as JSON, each case with the reference's answer:
- ``is_concurrency_key`` on names built from the banned parts, separators and cases;
- one ``policy.toml`` text through the steps ``parse_control`` takes for a file (``tomllib``,
  the banned-key walk, ``parse_policy``): the error list and the policy it builds;
- ``_secret_scan`` on texts with token-shaped strings on chosen lines;
- texts ``tomllib`` refuses, and texts only TOML 1.1 allows, which ``tomllib`` reads from
  Python 3.15;
- one ``aliases.toml`` and one ``routes.toml`` through the reference's steps for them
  (``tomllib``, the banned-key walk, ``parse_routes``, ``parse_aliases``,
  ``resolve_offerings``): the error list, the entries, the aliases and the offerings;
- one ``hosts.toml`` through ``tomllib``, the banned-key walk and ``parse_hosts``: the error
  list and the places;
- one bundle through ``parse_control``, and ``apply_problems`` on the config it builds;
- two bundles through ``snapshot.diff`` and ``snapshot.bundle_hash``, and whether
  ``difflib``'s autojunk changes the diff of a file in them.

Given ``{"folders": [{"path": ..., "other_owner": ..., "last": ...}, ...]}`` instead, it
answers only those: ``snapshot.read_bundle`` on each control folder the test made (as
another user when ``other_owner``), and ``snapshot.prepare_apply`` against ``last``.

Given ``{"applies": {"db": ..., "steps": [{"path": ..., "hash": ..., "now": ...}, ...]}}``,
it runs the records of ``orch policy apply`` (``Manager._plan`` and ``_op_policy_apply`` in
``manager/ops.py``, up to the ``policy_applied`` event) on a new database, one step a folder,
``hash`` null meaning the hash just planned; it prints each step's answer. Given
``{"dump": ...}``, it prints the rows of the tables an apply writes in a database. Given
``{"templates": ...}``, a control folder, it writes the templates there as ``orch init`` does
(``init._write_new`` of each of ``init.TEMPLATE_FILES``) and prints the list, the texts and
which it wrote.

It also prints the type names and the tables the reference's sentences use. The test sends,
on standard input, the files and texts of its departure table
(``{"departures": [{"file": ..., "text": ...}, ...]}``); the driver answers them the same way
under ``departures``, with a good file for the other half of an alias and route bundle. It
may also send ``bounds`` (policy texts answered like the policy cases, with the policy),
``secret_departures`` (``[name, text]`` pairs answered by ``_secret_scan``) and
``bundle_departures`` (bundles answered like the bundle cases). Token-shaped strings are
made at run time, here and in the test, so this file holds no secret-shaped literal.

Usage: python3 -I policy_driver.py <repository>/src < departures.json
"""

from __future__ import annotations

import dataclasses
import datetime
import difflib
import json
import os
import random
import re
import string
import sys
import tomllib
from pathlib import Path

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import events  # noqa: E402
from orch.control import init as control_init  # noqa: E402
from orch.control import schema as s  # noqa: E402
from orch.control import snapshot as sn  # noqa: E402
from orch.store import db as store_db  # noqa: E402
from orch.store import repo as store  # noqa: E402

RNG = random.Random(20261217)
B62 = string.ascii_letters + string.digits

# ------------------------------------------------------------------------- TOML writer

BARE = re.compile(r"[A-Za-z0-9_-]+")


def key(k: str) -> str:
    return k if BARE.fullmatch(k) else json.dumps(k, ensure_ascii=False)


def value(v: object) -> str:
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, str):
        return json.dumps(v, ensure_ascii=False)
    if isinstance(v, datetime.date):
        return v.isoformat()
    if isinstance(v, list):
        return "[" + ", ".join(value(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join(f"{key(k)} = {value(x)}" for k, x in v.items()) + " }"
    raise TypeError(v)


def dumps(doc: dict[str, object]) -> str:
    """Root values first, then one [section] per table; deeper tables are inline."""
    lines = [f"{key(k)} = {value(v)}" for k, v in doc.items() if not isinstance(v, dict)]
    for k, v in doc.items():
        if isinstance(v, dict):
            lines.append(f"[{key(k)}]")
            lines += [f"{key(kk)} = {value(vv)}" for kk, vv in v.items()]
    return "".join(line + "\n" for line in lines)


# ------------------------------------------------------------------------- policy cases

BOOLS = [True, False]
#: Per key: good values, values of the right type its check refuses, values that test the
#: wording of the number they quote.
VALUES: dict[str, list[object]] = {
    "memory.mode": ["max", "normal", "MAX", "", "fast", "it's", "정상"],
    "quota.aimd_enabled": BOOLS,
    "quota.reserve_at_90pct": BOOLS,
    "quota.human_reserve_pct": [0, 20, 50, -1, 51, 100, 2**62],
    "credits.allow_claude_overage_fallback": BOOLS,
    "credits.allow_google_ai_credits": BOOLS,
    "agy.login_homes": [1, 2, 8, 0, 9, -3],
    "merge_queue.backpressure_enabled": BOOLS,
    "merge_queue.backpressure_threshold_min": [1, 60, 0, -5, 10**12],
    "placement.transfer_time_to_gib_per_min": [
        0.25,
        1,
        2.5,
        3,
        0,
        0.0,
        -0.0,
        -0.5,
        -1,
        1e-05,
        0.0001,
        1e16,
        1e15,
        123456.789,
        1.5e-07,
    ],
    "placement.mac_large_artifact_wait_max_min": [0, 30, -1, 7],
    "commander.soft_guard_mode": ["warn", "reject", "Warn", "block", ""],
    "alerts.cost_usd_thresholds": [
        [],
        [20.0, 50.0, 100.0],
        [1, 2, 3],
        [5],
        [0],
        [-1, 2],
        [3, 2],
        [1, 1.0],
        [1.5, 1.5000001],
        [True],
        ["a"],
        [1, [2]],
        [0.1, 0.2, 1e16],
        [2**63 - 1, 9.3e18],
        [1, {"a": 1}],
    ],
    "alerts.webhook_url_keychain_ref": ["", "orch-webhook", "https://hooks.example/x", "a://b", ":// "],
    "alerts.notify_on_goal_complete": BOOLS,
    "remote_control.enabled": BOOLS,
    "ui.intent_enabled": BOOLS,
}
WRONG: list[object] = [
    True,
    0,
    -2,
    1.5,
    "x",
    "",
    [],
    [1],
    {},
    {"a": 1},
    datetime.date(1979, 5, 27),
    [{"b": "c"}],
]
BANNED_NAMES = ["max_workers", "workerSlots", "MAX_PARALLEL", "num-concurrent", "Slots", "x.workers"]
OTHER_NAMES = ["extra", "mode2", "Mode", "로그", "a b", "worker", "slot", ""]


def nested_banned() -> object:
    name = RNG.choice(BANNED_NAMES)
    return RNG.choice([{name: 1}, [{name: True}], {"inner": {name: "x"}}, [1, {"k": [{name: 2}]}]])


def accepted(section: str, name: str, v: object) -> bool:
    errors: list[str] = []
    s.parse_policy({section: {name: v}}, errors)
    return not errors


#: The values of VALUES the reference accepts, for files with no problem.
GOOD = {k: [v for v in vals if accepted(*k.split("."), v)] for k, vals in VALUES.items()}


def section_value(section: str, keys: dict[str, object], clean: bool) -> object:
    table: dict[str, object] = {}
    for name in keys:
        if RNG.random() < 0.55:
            r = RNG.random()
            if clean:
                table[name] = RNG.choice(GOOD[f"{section}.{name}"])
            elif r < 0.75:
                table[name] = RNG.choice(VALUES[f"{section}.{name}"])
            elif r < 0.93:
                table[name] = RNG.choice(WRONG)
            else:
                table[name] = nested_banned()
    if clean:
        return table
    if RNG.random() < 0.12:
        table[RNG.choice(OTHER_NAMES)] = RNG.choice([1, "x", True, nested_banned()])
    if RNG.random() < 0.06:
        table[RNG.choice(BANNED_NAMES)] = RNG.choice([3, {"a": 1}])
    return table


def policy_doc() -> dict[str, object]:
    clean = RNG.random() < 0.15
    doc: dict[str, object] = {}
    for section, (_cls, keys) in s._POLICY_SPEC.items():
        if RNG.random() < 0.6:
            wrong = not clean and RNG.random() < 0.05
            doc[section] = RNG.choice(WRONG[:9]) if wrong else section_value(section, keys, clean)
    if clean:
        return doc
    if RNG.random() < 0.15:
        doc[RNG.choice(OTHER_NAMES + ["memoryx", "Quota"])] = RNG.choice([1, {"a": True}, [1]])
    if RNG.random() < 0.08:
        doc[RNG.choice(BANNED_NAMES)] = RNG.choice([3, {"a": 1}, nested_banned()])
    return doc


def check_policy(text: str) -> dict[str, object]:
    """The steps ``parse_control`` takes for policy.toml."""
    errors: list[str] = []
    try:
        doc = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        errors.append(f"{s.POLICY}: TOML 문법 오류: {e}")
        return {"text": text, "errors": errors, "policy": None}
    s._ban_walk(s.POLICY, doc, "", errors)
    policy = s.parse_policy(doc, errors)
    return {"text": text, "errors": errors, "policy": dataclasses.asdict(policy)}


def policy_cases() -> list[dict[str, object]]:
    out = []
    for _ in range(1500):
        text = dumps(policy_doc())
        tomllib.loads(text)  # the writer only writes TOML the reference reads
        out.append(check_policy(text))
    return out


# ------------------------------------------------------------------------- other cases

PARTS = [
    "max",
    "worker",
    "workers",
    "slot",
    "slots",
    "parallel",
    "parallelism",
    "concurrent",
    "concurrency",
    "num",
    "x1",
    "limit",
    "in",
    "Workers",
    "SLOTS",
    "Parallel",
]
SEPARATORS = ["_", "-", "", ".", " ", "__", "é", "1"]


def concurrency_names() -> list[list[object]]:
    names = sorted(s.BANNED_CONCURRENCY_KEYS) + [
        "MAX_WORKERS",
        "maxWorkers",
        "MaxConcurrent",
        "workerSlots",
        "ABCWorkers",
        "abcWorkers",
        "parallelx",
        "inconcurrent",
        "WORKERSx",
        "ÉSlots",
        "a1Parallelism",
        "Ｗorkers",
        "",
        "_",
    ]
    for _ in range(600):
        n = RNG.randint(1, 3)
        name = ""
        for i in range(n):
            part = RNG.choice(PARTS)
            if RNG.random() < 0.3:
                part = part.capitalize()
            name += (RNG.choice(SEPARATORS) if i else "") + part
        names.append(name)
    return [[name, s.is_concurrency_key(name)] for name in names]


def tokens() -> list[str]:
    return [
        "gh" + "p" + "_" + "".join(RNG.choice(B62) for _ in range(36)),
        "AK" + "IA" + "".join(RNG.choice(string.ascii_uppercase + string.digits) for _ in range(16)),
        "sk-" + "ant-" + "api03-" + "".join(RNG.choice(B62 + "-_") for _ in range(32)),
        "h" + "f_" + "".join(RNG.choice(B62) for _ in range(34)),
    ]


def secret_cases() -> list[dict[str, object]]:
    out = []
    filler = ["[quota]", "aimd_enabled = true", "# a note", "", 'mode = "max"', '설명 = "한국어"']
    for i in range(200):
        lines = [RNG.choice(filler) for _ in range(RNG.randint(0, 8))]
        for _ in range(RNG.randint(0, 3)):
            at = RNG.randint(0, len(lines))
            tok = RNG.choice(tokens())
            lines.insert(at, RNG.choice([f'x = "{tok}"', tok, f"# {tok} and more", f"a = '{tok}' b"]))
        text = "\n".join(lines) + RNG.choice(["", "\n"])
        name = RNG.choice([s.POLICY, s.HOSTS, "rubrics/default.md"]) if i % 3 else s.ROUTES
        errors: list[str] = []
        s._secret_scan(name, text, errors)
        out.append({"name": name, "text": text, "errors": errors})
    return out


# Refused by tomllib on every Python.
SYNTAX = [
    "a = \n",
    "[x\n",
    "a = 1\na = 2\n",
    "d = 1979-05-27T07:32:60Z\n",
    "d = 0000-01-01\n",
    "[quota]\n[quota]\n",
    "a.b = 1\na = 2\n",
    "x = 1__0\n",
    "s = 'it''s'\n",
]
# Allowed by TOML 1.1 only: tomllib refuses them up to Python 3.14 and reads them from 3.15.
TOML_1_1 = [
    "x = { a = 1,\n b = 2 }\n",
    "x = { a = 1, }\n",
    "t = 07:32\n",
    'e = "\\e"\n',
    'h = "\\x41"\n',
]


# ------------------------------------------------------------------------- aliases and routes

# No "codex": the engine has it on, the reference off (the test's GA-6 departures).
HARNESS_NAMES = ["claude", "agy", "opencode", "gemini", "Claude", "workers"]
ALIAS_NAMES = [
    "opus",
    "sonnet",
    "gpro",
    "copus",
    "x_1",
    "g-flash",
    "bad name",
    "ok\n",
    "a" * 64,
    "b" * 65,
    "",
    "slots",
]
MODELS = [
    "claude-opus-5-5",
    "opus",
    "gemini-3-pro",
    "",
    "  opus  ",
    "-x",
    " -x",
    "two words",
    "tab\tx",
    "x​y",
    "　y　",
    "a\x1cb",
    "\x1copus",
    "ok-1",
]
VENDOR_VALUES = ["anthropic", "google", "openai", "Google", 1]
ROUTE_NAMES = ["claude_plan", "google_plan", "anthropic_api", "x_plan", "CLAUDE_PLAN"]
EFFORT_VALUES = [None, None, None, "low", "max", "xhigh", "ultra", "", "High", 3]
ROLE_KEYS = [*s.ROLE_NAMES, *s.COMMANDER_ROLES, "review", "Build"]

GOOD_ALIASES = {
    "claude": {
        "opus": {"model": "claude-opus-5-5", "vendor": "anthropic"},
        "sonnet": {"model": "claude-sonnet-5-5", "vendor": "anthropic"},
    },
    "agy": {
        "gpro": {"model": "gemini-3-pro", "vendor": "google"},
        "copus": {"model": " claude-opus-5-5 ", "vendor": "anthropic"},
    },
}
GOOD_OFFERINGS = [
    {"harness": "claude", "route": "claude_plan", "model": "opus"},
    {"harness": "claude", "route": "claude_plan", "model": "sonnet", "effort": "high"},
    {"harness": "claude", "route": "claude_plan", "model": "opus", "effort": "low"},
    {"harness": "agy", "route": "google_plan", "model": "gpro"},
    {"harness": "agy", "route": "google_plan", "model": "copus", "effort": "max"},
]


def alias_entry() -> object:
    if RNG.random() < 0.08:
        return RNG.choice(WRONG[:9])
    e: dict[str, object] = {}
    if RNG.random() < 0.92:
        e["model"] = RNG.choice(MODELS) if RNG.random() < 0.92 else RNG.choice(WRONG[:9])
    if RNG.random() < 0.92:
        e["vendor"] = RNG.choice(VENDOR_VALUES)
    if RNG.random() < 0.08:
        e[RNG.choice(OTHER_NAMES + BANNED_NAMES)] = 1
    return e


def aliases_doc(clean: bool) -> dict[str, object]:
    if clean:
        return {"harness": {h: dict(t) for h, t in GOOD_ALIASES.items()}}
    harness: dict[str, object] = {}
    for h in RNG.sample(HARNESS_NAMES, RNG.randint(0, 4)):
        if RNG.random() < 0.06:
            harness[h] = RNG.choice(WRONG[:9])
            continue
        table: dict[str, object] = {}
        if h in GOOD_ALIASES and RNG.random() < 0.6:
            table.update(RNG.sample(sorted(GOOD_ALIASES[h].items()), RNG.randint(1, 2)))
            if RNG.random() < 0.25:  # one the person has not filled in yet
                name = RNG.choice(sorted(table))
                table[name] = {**table[name], "model": RNG.choice(["", "  "])}
        for a in RNG.sample(ALIAS_NAMES, RNG.randint(0, 3)):
            table[a] = alias_entry()
        harness[h] = table
    doc: dict[str, object] = {"harness": harness}
    if RNG.random() < 0.04:
        doc = {"harness": RNG.choice(WRONG[:8])}
    if RNG.random() < 0.08:
        doc[RNG.choice(OTHER_NAMES)] = 1
    return doc


def random_offering() -> object:
    if RNG.random() < 0.05:
        return RNG.choice(WRONG)
    o: dict[str, object] = {}
    pools = (
        ("harness", [*HARNESS_NAMES, "claude", "claude", "agy", "agy"]),
        ("route", [*ROUTE_NAMES, "claude_plan", "google_plan"]),
        ("model", [*ALIAS_NAMES[:6], *ALIAS_NAMES]),
    )
    for k, pool in pools:
        if RNG.random() < 0.95:
            o[k] = RNG.choice(pool) if RNG.random() < 0.94 else RNG.choice(WRONG[:9])
    effort = RNG.choice(EFFORT_VALUES)
    if effort is not None:
        o["effort"] = effort
    if RNG.random() < 0.05:
        o[RNG.choice(OTHER_NAMES + BANNED_NAMES)] = 1
    return o


def routes_doc(clean: bool) -> dict[str, object]:
    roles: dict[str, object] = {}
    for role in ROLE_KEYS:
        named = role in s.ROLE_NAMES
        if clean:
            if not named and (role not in s.COMMANDER_ROLES or RNG.random() < 0.8):
                continue
            roles[role] = {"offerings": [dict(o) for o in RNG.sample(GOOD_OFFERINGS, RNG.randint(1, 3))]}
            continue
        if RNG.random() >= (0.85 if named else 0.1):
            continue
        r = RNG.random()
        if r < 0.04:
            roles[role] = RNG.choice(WRONG[:8])
            continue
        table: dict[str, object] = {}
        if r < 0.08:
            pass
        elif r < 0.12:
            table["offerings"] = RNG.choice(WRONG[:9])
        else:
            table["offerings"] = [
                dict(RNG.choice(GOOD_OFFERINGS)) if RNG.random() < 0.5 else random_offering()
                for _ in range(RNG.randint(0, 3))
            ]
        if RNG.random() < 0.05:
            table[RNG.choice(OTHER_NAMES)] = 1
        roles[role] = table
    doc: dict[str, object] = {"roles": roles}
    if not clean and RNG.random() < 0.04:
        doc = {} if RNG.random() < 0.5 else {"roles": RNG.choice(WRONG[:8])}
    if not clean and RNG.random() < 0.06:
        doc[RNG.choice(OTHER_NAMES)] = 1
    return doc


def check_routes(aliases_text: str, routes_text: str) -> dict[str, object]:
    """The steps ``parse_control`` takes for routes.toml and aliases.toml."""
    errors: list[str] = []
    docs = {}
    for name, text in ((s.ROUTES, routes_text), (s.ALIASES, aliases_text)):
        docs[name] = tomllib.loads(text)
        s._ban_walk(name, docs[name], "", errors)
    entries = s.parse_routes(docs[s.ROUTES], errors)
    aliases = s.parse_aliases(docs[s.ALIASES], errors)
    offerings = None
    try:
        resolved = s.resolve_offerings(entries, aliases)
        offerings = {r: [dataclasses.asdict(o) for o in items] for r, items in resolved.items()}
    except s.ControlError as e:
        errors += e.errors
    return {
        "aliases_text": aliases_text,
        "routes_text": routes_text,
        "errors": errors,
        "entries": {r: [dataclasses.asdict(e) for e in items] for r, items in entries.items()},
        "aliases": {h: {a: dataclasses.asdict(x) for a, x in per.items()} for h, per in aliases.items()},
        "offerings": offerings,
    }


GOOD_ALIASES_TEXT = dumps({"harness": GOOD_ALIASES})
GOOD_ROUTES_TEXT = dumps({"roles": {r: {"offerings": [GOOD_OFFERINGS[0]]} for r in s.ROLE_NAMES}})


def departure(file: str, text: str) -> dict[str, object]:
    """One departure text, with the reference's errors; the bundle's other file is a good one."""
    if file == s.POLICY:
        return {"file": file, "text": text, "errors": check_policy(text)["errors"]}
    if file == s.HOSTS:
        return {"file": file, "text": text, "errors": check_hosts(text)["errors"]}
    aliases_text, routes_text = (text, GOOD_ROUTES_TEXT) if file == s.ALIASES else (GOOD_ALIASES_TEXT, text)
    answer = check_routes(aliases_text, routes_text)
    return {"file": file, "text": text, **{k: answer[k] for k in ("aliases_text", "routes_text", "errors")}}


def tables() -> dict[str, object]:
    return {
        "harnesses": list(s.HARNESSES),
        "off_harnesses": dict(s.OFF_HARNESSES),
        "vendors": list(s.VENDORS),
        "harness_vendors": {h: list(v) for h, v in s.HARNESS_VENDORS.items()},
        "efforts": {h: sorted(e, key=s._effort_rank) for h, e in s.EFFORTS.items()},
        "route_table": [[name, *rest] for name, rest in s.ROUTE_TABLE.items()],
        "api_routes": sorted(s.API_ROUTES),
        "role_names": list(s.ROLE_NAMES),
        "commander_roles": list(s.COMMANDER_ROLES),
        "model_hint": dict(s._MODEL_HINT),
        "host_kinds": list(s.HOST_KINDS),
        "host_keys": {k: list(v) for k, v in s.HOST_KEYS.items()},
    }


def routes_cases() -> list[dict[str, object]]:
    out = []
    for _ in range(1500):
        clean = RNG.random() < 0.2
        texts = [dumps(aliases_doc(clean)), dumps(routes_doc(clean))]
        out.append(check_routes(*texts))
    return out


# ------------------------------------------------------------------------- hosts cases

HOST_IDS = ["mac", "m2", "vm1", "vm-2", "d_l", "dr", "bad name", "x" * 65, "slots", "ok\n"]
HOST_VALUES: dict[str, list[object]] = {
    "kind": [*s.HOST_KINDS, *s.HOST_KINDS, "Mac", "vm", "", 3],
    "enabled": [True, False, 1, "yes"],
    "memory_gib_hint": [8, 16.5, 0, -1, 0.0, 2**63 - 1, True, "8"],
    "r2_image": ["orch-r2:latest", "ghcr.io/me/r2@sha256:ab", "x\n", "-bad", "", "a b", ".x", 3],
    "ssh_target": [
        "me@vm1",
        "vm1",
        "me@[::1]",
        "[::1]",
        "a.b-c_d@host:22",
        "-oProxy",
        "a%b",
        "@x",
        "x@",
        "a@b@c",
        "a" * 254,
        "a" * 255,
        "me@vm1\n",
        "",
        5,
    ],
    "provider": ["hetzner", "", 1],
    "usd_per_hour": [0, 0.5, 2, -0.1, -1, "1"],
    "spot": [True, False, 0],
    "managed": [True, False, "no"],
    "parent": [*HOST_IDS[:6], "", "gone", 7],
    "agy_worker_users": [
        [],
        ["agy1"],
        ["agy1", "agy2"],
        ["agy1", "agy1"],
        ["Bob"],
        ["bob\n"],
        ["_x"],
        ["a" * 32],
        ["a" * 33],
        [1],
        "agy1",
    ],
}
GOOD_HOSTS: dict[str, dict[str, object]] = {
    "mac": {"kind": "mac", "memory_gib_hint": 32},
    "d_l": {"kind": "docker_local", "r2_image": "orch-r2:latest", "enabled": True},
    "vm1": {"kind": "ssh_vm", "ssh_target": "me@vm1", "usd_per_hour": 0.5, "agy_worker_users": ["agy1"]},
    "dr": {
        "kind": "docker_remote",
        "r2_image": "ghcr.io/me/r2@sha256:ab",
        "ssh_target": "me@vm1",
        "parent": "vm1",
        "managed": True,
    },
}


def host_entry(host_id: str) -> object:
    if RNG.random() < 0.05:
        return RNG.choice(WRONG[:9])
    if host_id in GOOD_HOSTS and RNG.random() < 0.4:
        entry = dict(GOOD_HOSTS[host_id])
        if RNG.random() < 0.5:
            k = RNG.choice(sorted(HOST_VALUES))
            entry[k] = RNG.choice(HOST_VALUES[k])
        return entry
    entry: dict[str, object] = {}
    if RNG.random() < 0.93:
        entry["kind"] = RNG.choice(HOST_VALUES["kind"])
    kind = entry.get("kind")
    keys = (
        s.HOST_KEYS.get(kind, s.HOST_KEYS["docker_remote"]) if isinstance(kind, str) else s.HOST_KEYS["mac"]
    )
    for k in keys[1:]:
        if RNG.random() < 0.45:
            entry[k] = RNG.choice(HOST_VALUES[k])
    # A place usually has what its kind needs, so the later checks are reached.
    if kind in s.DOCKER_KINDS and "r2_image" not in entry and RNG.random() < 0.7:
        entry["r2_image"] = RNG.choice(HOST_VALUES["r2_image"][:2])
    if kind in s.REMOTE_KINDS and "ssh_target" not in entry and RNG.random() < 0.7:
        entry["ssh_target"] = RNG.choice(HOST_VALUES["ssh_target"][:3])
    if RNG.random() < 0.08:
        k = RNG.choice(s.HOST_KEYS["docker_remote"][1:])
        entry[k] = RNG.choice(HOST_VALUES[k])
    if RNG.random() < 0.05:
        entry[RNG.choice(OTHER_NAMES + BANNED_NAMES)] = 1
    return entry


def hosts_doc() -> dict[str, object]:
    if RNG.random() < 0.2:
        ids = set(RNG.sample(sorted(GOOD_HOSTS), RNG.randint(1, 4)))
        if "dr" in ids:
            ids.add("vm1")
        # Names in sorted order: the engine keeps a table's keys sorted, and the list of
        # mac places in a sentence comes in the file's order in the reference.
        return {"hosts": {i: dict(GOOD_HOSTS[i]) for i in sorted(ids)}}
    hosts = {i: host_entry(i) for i in sorted(RNG.sample(HOST_IDS, RNG.randint(0, 4)))}
    if RNG.random() < 0.1:
        hosts["m2"] = {"kind": "mac"}
        hosts = dict(sorted(hosts.items()))
    doc: dict[str, object] = {"hosts": hosts}
    if RNG.random() < 0.04:
        doc = {"hosts": RNG.choice(WRONG[:8])}
    if RNG.random() < 0.06:
        doc[RNG.choice(OTHER_NAMES)] = 1
    return doc


def check_hosts(text: str) -> dict[str, object]:
    """The steps ``parse_control`` takes for hosts.toml."""
    errors: list[str] = []
    doc = tomllib.loads(text)
    s._ban_walk(s.HOSTS, doc, "", errors)
    hosts = s.parse_hosts(doc, errors)
    return {"text": text, "errors": errors, "hosts": {i: dataclasses.asdict(h) for i, h in hosts.items()}}


def hosts_cases() -> list[dict[str, object]]:
    return [check_hosts(dumps(hosts_doc())) for _ in range(1500)]


# ------------------------------------------------------------------------- bundle cases

GOOD_HOSTS_TEXT = dumps({"hosts": {i: GOOD_HOSTS[i] for i in sorted(GOOD_HOSTS)}})
RUBRIC_NAMES = ["strict", "ok-2", "bad name", "", "a/b", "x" * 65]


def bundle_files() -> dict[str, str]:
    """A bundle: each TOML file good, random, unreadable or missing; rubrics; maybe a secret."""
    makers = {
        s.POLICY: ("", lambda: dumps(policy_doc())),
        s.ROUTES: (GOOD_ROUTES_TEXT, lambda: dumps(routes_doc(RNG.random() < 0.3))),
        s.HOSTS: (GOOD_HOSTS_TEXT, lambda: dumps(hosts_doc())),
        s.ALIASES: (GOOD_ALIASES_TEXT, lambda: dumps(aliases_doc(RNG.random() < 0.3))),
    }
    files: dict[str, str] = {}
    for name, (good, make) in makers.items():
        r = RNG.random()
        if r < 0.05:
            continue
        if r < 0.09:
            files[name] = RNG.choice(SYNTAX)
        elif r < 0.3:
            files[name] = make()
        else:
            files[name] = good
    if RNG.random() < 0.92:
        files[s.rubric_file(s.DEFAULT_RUBRIC)] = "판정 기준\n"
    for n in RNG.sample(RUBRIC_NAMES, RNG.randint(0, 2)):
        files[f"{s.RUBRIC_DIR}/{n}.md"] = f"{n}\n"
    if files and RNG.random() < 0.06:
        name = RNG.choice(sorted(files))
        files[name] += "\n# " + RNG.choice(tokens()) + "\n"
    return dict(sorted(files.items()))


# Aliases whose models a check of the whole bundle compares: the same model under two
# vendors (DN-04) and worker roles without a verifier of another model (DN-24).
APPLY_ALIASES = {"agy": ["copus", "gflash", "gpro"], "claude": ["opus", "sonnet"]}
APPLY_MODELS = {
    "claude": ["claude-opus-5-5", "opus", "claude-opus-5-5-20260101", "sonnet", "claude-sonnet-5-5"],
    "agy": ["gemini-3-pro", "gemini-3-pro@001", "gemini-3-flash", "opus", "claude-opus-5-5", "sonnet"],
}
ROUTE_OF = {"claude": "claude_plan", "agy": "google_plan"}


def apply_files() -> dict[str, str]:
    """A bundle the schema takes, with aliases and routes drawn for the whole-bundle checks.
    Harnesses and aliases are written in sorted order, as the engine reads them."""
    aliases: dict[str, object] = {}
    for h in sorted(APPLY_ALIASES):
        per = {
            a: {"model": RNG.choice(APPLY_MODELS[h]), "vendor": RNG.choice(s.HARNESS_VENDORS[h])}
            for a in APPLY_ALIASES[h]
        }
        if RNG.random() < 0.3:
            per["spare"] = {"model": "", "vendor": s.HARNESS_VENDORS[h][0]}
        aliases[h] = dict(sorted(per.items()))
    pairs = [(h, a) for h in sorted(APPLY_ALIASES) for a in APPLY_ALIASES[h]]
    roles = {
        role: {
            "offerings": [
                {"harness": h, "route": ROUTE_OF[h], "model": a}
                for h, a in RNG.sample(pairs, RNG.randint(1, 2))
            ]
        }
        for role in s.ROLE_NAMES
    }
    return {
        s.ALIASES: dumps({"harness": aliases}),
        s.HOSTS: GOOD_HOSTS_TEXT,
        s.POLICY: "",
        s.ROUTES: dumps({"roles": roles}),
        s.rubric_file(s.DEFAULT_RUBRIC): "판정 기준\n",
    }


def config_json(c: s.ControlConfig) -> dict[str, object]:
    def roles(m: dict[object, tuple[object, ...]]) -> list[object]:
        return [[getattr(r, "value", r), [dataclasses.asdict(o) for o in items]] for r, items in m.items()]

    return {
        "policy": dataclasses.asdict(c.policy),
        "routes": roles(c.routes),
        "commander_routes": roles(c.commander_routes),
        "hosts": {i: dataclasses.asdict(h) for i, h in c.hosts.items()},
        "aliases": {h: {a: dataclasses.asdict(x) for a, x in per.items()} for h, per in c.aliases.items()},
        "rubrics": dict(c.rubrics),
        "offerings": [o.id for o in c.offerings()],
        "rubric_version": c.rubric_version(),
    }


def check_bundle(files: dict[str, str]) -> dict[str, object]:
    """``parse_control`` on a bundle, then ``apply_problems`` on the config it builds."""
    try:
        config = s.parse_control(files)
    except s.ControlError as e:
        return {"files": files, "errors": e.errors, "config": None, "apply": None}
    return {"files": files, "errors": [], "config": config_json(config), "apply": s.apply_problems(config)}


def good_bundle(policy: str) -> dict[str, str]:
    """The good alias, route and hosts files and the default rubric, with ``policy``."""
    return {
        s.ALIASES: GOOD_ALIASES_TEXT,
        s.HOSTS: GOOD_HOSTS_TEXT,
        s.POLICY: policy,
        s.ROUTES: GOOD_ROUTES_TEXT,
        s.rubric_file(s.DEFAULT_RUBRIC): "판정 기준\n",
    }


# One concurrency key named twice, by a quoted key and in its table: ``ControlError`` keeps
# one of two equal errors. Two different keys stay two.
REPEATED = ['"ui.workers" = 1\n[ui]\nworkers = 2\n', "[ui]\nworkers = 2\nslots = 3\n"]


def bundle_cases() -> list[dict[str, object]]:
    return (
        [check_bundle(bundle_files()) for _ in range(1000)]
        + [check_bundle(apply_files()) for _ in range(500)]
        + [check_bundle(good_bundle(policy)) for policy in REPEATED]
    )


# ------------------------------------------------------------------------- diff cases

DIFF_NAMES = [
    s.POLICY,
    s.ROUTES,
    s.HOSTS,
    s.ALIASES,
    "rubrics/default.md",
    "rubrics/strict.md",
    "rubrics/한글.md",
]
DIFF_LINES = [
    "",
    "[a]",
    "x = 1",
    'y = "값"',
    "# 주석",
    "}",
    "  - item",
    "\t탭",
    'q = "\\"\\\\"',
    "\x00\x1f\x7f",
    "😀",
]
# Mostly "\n", and every other break str.splitlines knows.
BREAKS = ["\n"] * 14 + ["\r\n", "\r", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029"]
POPULAR = ["", "}", "  end", "x = 1"]


def diff_line(vocab: list[str]) -> str:
    return RNG.choice(vocab) + RNG.choice(BREAKS)


def diff_text(count: int, vocab: list[str]) -> str:
    text = "".join(diff_line(vocab) for _ in range(count))
    return text.rstrip("\n") if RNG.random() < 0.3 else text


def edited(text: str, vocab: list[str], edits: int) -> str:
    """Lines inserted, deleted, replaced or moved."""
    lines = text.splitlines(keepends=True)
    for _ in range(RNG.randint(0, edits)):
        r, at = RNG.random(), RNG.randint(0, len(lines))
        if r < 0.35:
            lines[at:at] = [diff_line(vocab) for _ in range(RNG.randint(1, 3))]
        elif r < 0.65:
            del lines[at : at + RNG.randint(1, 3)]
        elif r < 0.9:
            lines[at : at + 1] = [diff_line(vocab)]
        else:
            block = lines[at : at + RNG.randint(1, 5)]
            del lines[at : at + len(block)]
            to = RNG.randint(0, len(lines))
            lines[to:to] = block
    return "".join(lines)


def diff_pair() -> tuple[dict[str, str] | None, dict[str, str]]:
    """Bundles of up to 30 lines a file: files kept, edited, rewritten, removed and added."""
    names = RNG.sample(DIFF_NAMES, RNG.randint(0, 4))
    vocab = DIFF_LINES + [f"line {i}" for i in range(RNG.randint(0, 40))]
    applied = {n: diff_text(RNG.randint(0, 30), vocab) for n in names}
    current: dict[str, str] = {}
    for n in names:
        r = RNG.random()
        if r < 0.1:
            continue
        if r < 0.25:
            current[n] = applied[n]
        elif r < 0.85:
            current[n] = edited(applied[n], vocab, 4)
        else:
            current[n] = diff_text(RNG.randint(0, 30), vocab)
    for n in RNG.sample([x for x in DIFF_NAMES if x not in names], RNG.randint(0, 2)):
        current[n] = diff_text(RNG.randint(0, 10), vocab)
    return (None if RNG.random() < 0.1 else applied), current


def big_pair() -> tuple[dict[str, str], dict[str, str]]:
    """One rubric of 150 to 700 lines, half of them a few popular lines (difflib's autojunk
    leaves a line out of its index when a file of 200 lines or more has it often)."""
    n = RNG.randint(150, 700)
    text = "".join(
        (RNG.choice(POPULAR) if RNG.random() < 0.5 else f"line {RNG.randint(0, n)}") + "\n" for _ in range(n)
    )
    vocab = POPULAR + [f"new {i}" for i in range(20)]
    return {"rubrics/default.md": text}, {"rubrics/default.md": edited(text, vocab, 12)}


def autojunk_matters(applied: dict[str, str] | None, current: dict[str, str]) -> bool:
    before = applied or {}
    for name in set(before) | set(current):
        a, b = sn._lines(before.get(name) or ""), sn._lines(current.get(name) or "")
        if (
            difflib.SequenceMatcher(None, a, b).get_opcodes()
            != difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes()
        ):
            return True
    return False


def diff_case(applied: dict[str, str] | None, current: dict[str, str]) -> dict[str, object]:
    return {
        "applied": applied,
        "current": current,
        "diff": sn.diff(applied, current),
        "hash_applied": None if applied is None else sn.bundle_hash(applied),
        "hash_current": sn.bundle_hash(current),
        "autojunk_matters": autojunk_matters(applied, current),
    }


def diff_cases() -> list[dict[str, object]]:
    return [diff_case(*diff_pair()) for _ in range(700)] + [diff_case(*big_pair()) for _ in range(150)]


def scan(name: str, text: str) -> dict[str, object]:
    errors: list[str] = []
    s._secret_scan(name, text, errors)
    return {"name": name, "text": text, "errors": errors}


# ------------------------------------------------------------------------- folder cases


def folder_case(path: str, other_owner: bool, last: dict[str, str] | None) -> dict[str, object]:
    """``read_bundle`` and ``prepare_apply`` on a folder; an OSError they let out is named."""
    real = os.getuid
    if other_owner:
        os.getuid = lambda: real() + 1
    try:
        try:
            b = sn.read_bundle(Path(path))
        except OSError as e:
            return {"raised": type(e).__name__}
        out: dict[str, object] = {
            "raised": None,
            "files": b.files,
            "ignored": list(b.ignored),
            "errors": list(b.errors),
        }
        try:
            plan = sn.prepare_apply(Path(path), last)
        except s.ControlError as e:
            out["apply"] = {"refused": e.errors}
        else:
            out["apply"] = {
                "refused": None,
                "config": config_json(plan.config),
                "files": plan.files,
                "hash": plan.hash,
                "diff": plan.diff_text,
                "changed": plan.changed,
                "ignored": list(plan.ignored),
            }
        return out
    finally:
        os.getuid = real


# ------------------------------------------------------------------------- apply steps

APPLY_TABLES = ("policy_snapshots", "offerings", "hosts", "events", "id_counters")


def apply_step(conn: store.Connection, path: str, want: str | None, now: float) -> dict[str, object]:
    """``_op_policy_apply`` without the manager: the plan, the hash check and the records."""
    try:
        plan = sn.prepare_apply(Path(path), store.latest_policy_snapshot(conn))
    except s.ControlError:
        return {"refused": True}
    if plan.hash != (plan.hash if want is None else want):
        return {"stale": True}
    if not plan.changed:
        return {"changed": False, "hash": plan.hash}
    with conn:
        sid = store.insert_policy_snapshot(conn, plan.hash, plan.files, now=now)
        store.upsert_offerings(conn, plan.config.offerings(), now=now)
        store.upsert_hosts(conn, {h.id: dataclasses.asdict(h) for h in plan.config.hosts.values()}, now=now)
        events.emit(
            conn,
            events.Kind.POLICY_APPLIED,
            events.Level.INFO,
            subject_ids={},
            payload={"snapshot": sid, "hash": plan.hash[:16]},
            now=now,
        )
    return {"changed": True, "snapshot_id": sid, "hash": plan.hash}


def applies(given: dict[str, object]) -> list[dict[str, object]]:
    conn = store_db.open_db(given["db"])
    store_db.migrate(conn)
    return [apply_step(conn, st["path"], st["hash"], st["now"]) for st in given["steps"]]


def dump(path: str) -> dict[str, list[list[object]]]:
    conn = store_db.open_db(path, readonly=True)
    return {t: [list(r) for r in conn.execute(f'SELECT * FROM "{t}" ORDER BY rowid')] for t in APPLY_TABLES}


def templates(control: str) -> dict[str, object]:
    """The template part of ``init.init``, on a control folder the test made."""
    names = list(control_init.TEMPLATE_FILES)
    written = [n for n in names if control_init._write_new(Path(control) / n, control_init.template_text(n))]
    return {
        "files": names,
        "texts": {n: control_init.template_text(n) for n in names},
        "written": written,
    }


def main() -> None:
    sent = json.load(sys.stdin)
    if "templates" in sent:
        print(json.dumps({"templates": templates(sent["templates"])}, ensure_ascii=False))
        return
    if "applies" in sent:
        print(json.dumps({"applies": applies(sent["applies"])}, ensure_ascii=False))
        return
    if "dump" in sent:
        print(json.dumps({"dump": dump(sent["dump"])}, ensure_ascii=False))
        return
    if "folders" in sent:
        folders = [folder_case(f["path"], f["other_owner"], f["last"]) for f in sent["folders"]]
        print(json.dumps({"folders": folders}, ensure_ascii=False))
        return
    departures = sent["departures"]
    print(
        json.dumps(
            {
                "type_names": {t.__name__: name for t, name in s._TYPE_NAMES.items()},
                "tables": tables(),
                "concurrency_keys": concurrency_names(),
                "policy": policy_cases(),
                "secrets": secret_cases(),
                "syntax": [check_policy(text) for text in SYNTAX],
                "python": sys.version.split()[0],
                "tomllib_reads_toml_1_1": sys.version_info >= (3, 15),
                "toml_1_1": [check_policy(text) for text in TOML_1_1],
                "routes": routes_cases(),
                "hosts": hosts_cases(),
                "bundles": bundle_cases(),
                "diffs": diff_cases(),
                # Only the errors: the reference's policy would hold the infinities.
                "departures": [departure(d["file"], d["text"]) for d in departures],
                "bounds": [check_policy(text) for text in sent.get("bounds", [])],
                "secret_departures": [scan(name, text) for name, text in sent.get("secret_departures", [])],
                "bundle_departures": [check_bundle(files) for files in sent.get("bundle_departures", [])],
            },
            ensure_ascii=False,
        )
    )


main()
