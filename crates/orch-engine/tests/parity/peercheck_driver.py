"""Python side of the peercheck parity test (crates/orch-engine/tests/peercheck_parity.rs).

Runs the frozen reference ``src/orch/peercheck.py`` on cases and prints, as JSON, each case
with the reference's answer. No network, no ``ps`` call, no socket.

The cases are the ``ps`` captures and the parametrized (comm, args) lists of
``tests/test_peercheck.py`` (read with ``ast``, so pytest is not needed), every pid of those
captures under several manager settings, and seeded random rows, ``ps`` text and process
tables built from the same pieces.

Usage: python3 -I peercheck_driver.py <repository>/src <repository>/tests/test_peercheck.py
"""

from __future__ import annotations

import ast
import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 3:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import peercheck  # noqa: E402
from orch.peercheck import PeerIdentity, ProcessTableError, ProcRow  # noqa: E402

HOMES = ("/Users/dev", "/Users/someone", None)


def harvest(path: str) -> tuple[dict[str, str], list[tuple[str, str]]]:
    """Module-level string constants and every (comm, args, ...) tuple of a parametrize list."""
    tree = ast.parse(open(path, encoding="utf-8").read())
    consts: dict[str, str] = {}
    pairs: list[tuple[str, str]] = []
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            t = node.targets[0]
            if isinstance(t, ast.Name) and isinstance(node.value, ast.Constant):
                if isinstance(node.value.value, str):
                    consts[t.id] = node.value.value
        if not isinstance(node, ast.FunctionDef):
            continue
        for dec in node.decorator_list:
            if not (isinstance(dec, ast.Call) and getattr(dec.func, "attr", "") == "parametrize"):
                continue
            names = ast.literal_eval(dec.args[0])
            if not (isinstance(names, tuple) and names[:2] == ("comm", "args")):
                continue
            for case in ast.literal_eval(dec.args[1]):
                pairs.append((case[0], case[1]))
    return consts, pairs


def row_json(r: ProcRow) -> dict:
    return {
        "pid": r.pid,
        "ppid": r.ppid,
        "pgid": r.pgid,
        "uid": r.uid,
        "tty": r.tty,
        "comm": r.comm,
        "args": r.args,
        "tpgid": r.tpgid,
    }


def with_home(home: str | None):
    peercheck._own_home = lambda: home  # the tests patch it the same way


def parse_case(text: str) -> dict:
    try:
        table = peercheck.parse_ps(text)
    except ProcessTableError as e:
        return {"text": text, "error": str(e)}
    return {"text": text, "rows": [row_json(table[p]) for p in sorted(table)]}


def row_case(comm: str, args: str, home: str | None) -> dict:
    with_home(home)
    r = ProcRow(pid=1000, ppid=1, pgid=1000, uid=501, tty="ttys001", comm=comm, args=args)
    return {
        "comm": comm,
        "args": args,
        "home": home,
        "agent_name": peercheck._agent_name(r),
        "host_app": peercheck.agent_host_app(r),
        "cli_name": peercheck.agent_cli_name(r),
    }


def verdict_json(v) -> dict:
    return {"level": v.level.value, "reasons": list(v.reasons), "agent": v.agent, "code": v.code}


def human_case(table: dict, pid: int, uid: int, kw: dict, home: str | None) -> dict:
    with_home(home)
    v = peercheck.check_human_peer(
        PeerIdentity(pid=pid, uid=uid),
        table=table,
        my_uid=kw["my_uid"],
        manager_spawned_pgids=frozenset(kw["pgids"]),
        manager_pid=kw["manager_pid"],
        require_foreground=kw["require_foreground"],
    )
    return {
        "pid": pid,
        "uid": uid,
        "home": home,
        **kw,
        "verdict": verdict_json(v),
        "above": peercheck.agent_cli_above(pid, table),
        "ancestry": [r.pid for r in peercheck.ancestry(pid, table)],
    }


def commander_case(table: dict, pid: int, uid: int, lease, my_uid: int) -> dict:
    v = peercheck.check_commander_peer(
        PeerIdentity(pid=pid, uid=uid), table=table, lease_pgid=lease, my_uid=my_uid
    )
    return {"pid": pid, "uid": uid, "lease": lease, "my_uid": my_uid, "verdict": verdict_json(v)}


# --- random pieces ------------------------------------------------------------------

SPACES = [" ", " ", " ", "  ", "\t", "\x1c", "\x1f", "\xa0", " ", "　", "\x0b", "\x0c", "\r"]
WORDS = """
claude Claude CLAUDE agy codex Codex gemini opencode OpenCode node nodejs bun deno python3 python3.12
pypy3 Python zsh -zsh orch run x -e -c -p --print -r --require --import -C --verbose --type=renderer
cli.js claude.js claude.py claude.exe server.ts Helper (Renderer) (Plugin) () (a/b) Support Application
Σ İ claudé @anthropic-ai/claude-code @openai/codex @google/gemini-cli opencode-ai notclaude
""".split()
PATHS = [
    "/Applications/Claude.app/Contents/MacOS/Claude",
    "/Applications/Claude.app/Contents/MacOS/claude",
    "/Applications/Claude.app/Contents/Resources/claude",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper (GPU).app/Contents/MacOS/Claude Helper",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper (GPU).app/Contents/MacOS/Claude Helper (X)",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper ().app/Contents/MacOS/Claude Helper",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper (a(b).app/Contents/MacOS/Claude Helper",
    "/Applications/Claude.app/Contents/Frameworks/Other Helper.app/Contents/MacOS/Other Helper",
    "/Applications/Tools/Claude.app/Contents/MacOS/Claude",
    "/Applications/Tools.app/Claude.app/Contents/MacOS/Claude",
    "/Applications/.app/Contents/MacOS/",
    "/Applications/Claude.app.app/Contents/MacOS/Claude.app",
    "/Applications/claude.app/Contents/MacOS/claude",
    "/Applications/Claude.app/Contents/MacOS/Claude/",
    "/Applications//Claude.app/Contents/MacOS/Claude",
    "/Applications/./Claude.app/Contents/MacOS/Claude",
    "/System/Applications/Claude.app/Contents/MacOS/Claude",
    "/Users/dev/Applications/Claude.app/Contents/MacOS/Claude",
    "/Users/dev//Applications/Claude.app/Contents/MacOS/Claude",
    "/Users/someone/Applications/Claude.app/Contents/MacOS/Claude",
    "//Applications/Claude.app/Contents/MacOS/Claude",
    "/Users/dev/Library/Application Support/Claude/claude-code/2.1.336/claude",
    "/Users/dev/.local/bin/claude",
    "~/bin/claude",
    "./claude",
    "../bin/codex",
    "/opt/homebrew/bin/node",
    "/usr/bin/python3",
    "/x/node_modules/@anthropic-ai/claude-code/cli.js",
    "/home/dev/.bun/bin/opencode",
    "/bin/zsh",
]
COMMS = [
    "Claude",
    "claude",
    "Claude Helper",
    "Claude Helper (G",
    "Claude Helper (R",
    "node",
    "bun",
    "Python",
    "python3",
    "zsh",
    "2.1.336",
    "C",
    "agy",
    "codex",
    "OpenCode",
    "disclaimer",
    "",
]


HOST_ARGS = [
    "/Applications/Claude.app/Contents/MacOS/Claude",
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Plugin).app/Contents/MacOS/"
    "Claude Helper (Plugin) --type=utility",
    "/Users/dev/Applications/Claude.app/Contents/MacOS/Claude",
]


def rand_args(rng: random.Random) -> str:
    out: list[str] = []
    for _ in range(rng.randint(1, 6)):
        out.append(rng.choice(PATHS) if rng.random() < 0.35 else rng.choice(WORDS))
    return rng.choice([" ", " ", "  ", "\t"]).join(out)


def rand_comm(rng: random.Random, args: str) -> str:
    if rng.random() < 0.3 and args.split():
        # Where the kernel name agrees with the executable (first 16 code points).
        first = args.split()[0]
        return first.rsplit("/", 1)[-1][:16]
    return rng.choice(COMMS)


def ps_line(rng: random.Random, pid: int, ppid: int, pgid: int, tpgid: int, uid: int) -> str:
    sp = lambda: rng.choice(SPACES)  # noqa: E731
    tty = rng.choice(["??", "?", "-", "ttys001", "pts/0", "ttys002"])
    comm = rng.choice(COMMS) or "x"
    args = rand_args(rng) if rng.random() < 0.9 else ""
    pid_s = str(pid) if rng.random() < 0.95 else "00" + str(pid)
    tail = f"{sp()}{pid_s}" + (f"{sp()}{args}" if args else "")
    lead = sp() * rng.randint(0, 3)
    return f"{lead}{pid}{sp()}{ppid}{sp()}{pgid}{sp()}{tpgid}{sp()}{uid}{sp()}{tty} {comm}{tail}"


def rand_ps(rng: random.Random) -> str:
    lines = []
    pids = rng.sample(range(1, 60), rng.randint(1, 12))
    if rng.random() < 0.15:
        pids.append(pids[0])  # a forged duplicate row
    for pid in pids:
        if rng.random() < 0.1:
            lines.append(rng.choice(["", "junk", "PID PPID", "  12 x", " ", "1 2 3 4 5"]))
        lines.append(
            ps_line(
                rng,
                pid,
                rng.choice([0, 1, *pids]),
                rng.choice([pid, *pids]),
                rng.choice([-1, 0, pid, *pids]),
                rng.choice([0, 501, 1000]),
            )
        )
    return "\n".join(lines) + rng.choice(["", "\n"])


def rand_table(rng: random.Random) -> dict:
    pids = rng.sample(range(2, 40), rng.randint(1, 10))
    if rng.random() < 0.7:
        pids.append(1)
    table = {}
    for pid in pids:
        roll = rng.random()
        if roll < 0.45:
            args = rng.choice(
                ["-zsh", "/bin/zsh -l", "login -pf dev", "/usr/bin/python3 /Users/dev/bin/orch"]
            )
        elif roll < 0.65:
            args = rng.choice(HOST_ARGS)
        else:
            args = rand_args(rng)
        tty = rng.choice([None, "ttys001", "ttys002"])
        pgid = rng.choice([pid, *pids])
        table[pid] = ProcRow(
            pid=pid,
            ppid=0 if pid == 1 else rng.choice([1, 1, 99, *pids]),
            pgid=pgid,
            uid=rng.choice([501, 501, 501, 0, 1000]),
            tty=tty,
            comm=rand_comm(rng, args),
            args=args,
            tpgid=None if tty is None else rng.choice([None, pid, pgid, *pids]),
        )
    return table


def table_json(table: dict) -> list[dict]:
    return [row_json(table[p]) for p in sorted(table)]


def main() -> None:
    consts, pairs = harvest(sys.argv[2])
    rng = random.Random(20261212)
    out: dict = {"parse": [], "rows": [], "tables": []}

    captures = [consts["MACOS_PS"], consts["LINUX_PS"]]
    for text in captures:
        out["parse"].append(parse_case(text))
    for _ in range(400):
        out["parse"].append(parse_case(rand_ps(rng)))

    for comm, args in pairs:
        for home in HOMES:
            out["rows"].append(row_case(comm, args, home))
    for _ in range(3000):
        args = rand_args(rng)
        out["rows"].append(row_case(rand_comm(rng, args), args, rng.choice(HOMES)))

    tables = [peercheck.parse_ps(t) for t in captures]
    tables += [rand_table(rng) for _ in range(150)]
    for table in tables:
        cases, commanders = [], []
        pids = sorted(table) + [4999]
        for pid in pids:
            row_uid = table[pid].uid if pid in table else 501
            for uid in sorted({row_uid, 501}):
                for my_uid in (501, 1000):
                    for pgids in ([], [5020], [rng.choice(pids)]):
                        for manager_pid in (900, rng.choice(pids)):
                            for fg in (True, False):
                                kw = {
                                    "my_uid": my_uid,
                                    "pgids": pgids,
                                    "manager_pid": manager_pid,
                                    "require_foreground": fg,
                                }
                                cases.append(human_case(table, pid, uid, kw, rng.choice(HOMES)))
                for lease in (None, 0, 1, 5020, rng.choice(pids), table[pid].pgid if pid in table else 7):
                    commanders.append(commander_case(table, pid, uid, lease, rng.choice((501, 1000))))
        out["tables"].append({"rows": table_json(table), "human": cases, "commander": commanders})

    json.dump(out, sys.stdout, ensure_ascii=False)


main()
