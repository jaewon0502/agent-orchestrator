"""Shared fakes for tests/test_manager*.py (no tests here).

A ``World`` is one manager home in a temp dir: control files from the
templates (agy model filled in, a docker_local host turned on), a small
source repository on ``main`` (calc.py and its tests), fake ``claude`` and
``agy`` launchers, a fake judge run, a fake measurement and the test-only
``LocalR2Backend`` (R2 jobs run on the host with the real pytest).

The launchers find the card id in the prompt ("작업 카드 C00001"), count the
card's attempts in a file and pick a behaviour from ``behave.json``
(``{card_id: [behaviour per attempt...], "*": [...]}``; the last one repeats):

- ``"done"`` / ``{"do": "done", "files": {path: text}}``: writes the files, ends done.
- ``"nochange"``: ends done without changing anything.
- ``"blocked"``: ends with ``status: blocked`` (missing_env).
- ``{"do": "quota", "reset": epoch}``: Claude rate limit rejected, exit 1.
- ``{"do": "sleep", "s": seconds}``: init, then waits (ends on SIGINT like a CLI).

No real CLI, keychain, launchctl, docker or network is used.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from collections.abc import Callable, Mapping
from dataclasses import replace
from pathlib import Path
from typing import Any

from orch.adapters.agy import AgyAdapter
from orch.adapters.claude import R1_TOOLS, ClaudeAdapter
from orch.admission import MacPoint
from orch.control import init as control_init
from orch.human.protocol import Response, make_request
from orch.human.server import PeerContext
from orch.manager.core import Manager
from orch.model import CardState
from orch.paths import Paths
from orch.peercheck import PeerLevel
from orch.proc import RunResult
from orch.store import repo as store
from orch.types import Init, Result, Usage
from r2_local import LocalR2Backend

FAKE_CLI = Path(__file__).resolve().parent / "fakes" / "fake_cli.py"
GiB = 1 << 30
FAST = {"sigint_grace": 0.5, "term_grace": 0.5, "tick_s": 0.05, "cpu_busy_fn": lambda pgid: False}
HUMAN = PeerContext(pid=None, uid=None, level=PeerLevel.OPERATE)
VERIFIED = replace(HUMAN, identity_verified=True)
PASS_OUT = {"verdict": "PASS", "findings": [], "repro_tests": []}
FAIL_OUT = {"verdict": "FAIL", "findings": [{"text": "wrong result", "severity": "high"}], "repro_tests": []}
AGY_MODEL = "gemini-test"

BASE_FILES = {
    "README.md": "demo\n",
    "pytest.ini": "[pytest]\npythonpath = .\n",
    "calc.py": "def add(a, b):\n    return a + b\n",
    "tests/test_calc.py": (
        "from calc import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\n"
        "def test_add_zero():\n    assert add(0, 0) == 0\n"
    ),
}
RED_TEST = (
    "def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n\n\n"
    "def test_mul_zero():\n    from calc import mul\n\n    assert mul(5, 0) == 0\n"
)
CALC_WITH_MUL = "def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n"

LAUNCHER = r"""#!{python} -IS
import json, os, re, sys
HARNESS = {harness!r}
CFG = {cfg!r}
COUNTS = {counts!r}
FAKE = {fake!r}
R1_TOOLS = {tools!r}
argv = sys.argv[1:]


def flag(name):
    try:
        return argv[argv.index(name) + 1]
    except (ValueError, IndexError):
        return None


m = re.search(r"작업 카드 (C\d{{5}})", " ".join(argv))
card = m.group(1) if m else "unknown"
os.makedirs(COUNTS, exist_ok=True)
with open(os.path.join(COUNTS, card), "a") as f:
    f.write("x")
n = os.path.getsize(os.path.join(COUNTS, card))
with open(os.path.join(COUNTS, card + "." + HARNESS), "a") as f:
    f.write("x")
with open(CFG) as f:
    cfg = json.load(f)
plan = cfg.get(card) or cfg.get("*") or ["done"]
b = plan[min(n, len(plan)) - 1]
if isinstance(b, str):
    b = {{"do": b}}
model = flag("--model") or "m"
cwd = os.getcwd()
done = {{"status": "done", "claims": {{"done": "did it", "remaining": "", "caution": "", "ruled_out": []}}}}
blocked = {{"status": "blocked", "blocked_reason": "missing_env", "claims": done["claims"]}}
env = dict(os.environ)
if HARNESS == "claude":
    init = {{"type": "system", "subtype": "init", "session_id": "s1", "apiKeySource": "none",
            "claude_code_version": "2.1.336", "cwd": cwd, "tools": R1_TOOLS + ["StructuredOutput"],
            "mcp_servers": [], "model": model, "permissionMode": "default", "slash_commands": []}}

    def result(structured):
        return {{"type": "result", "subtype": "success", "is_error": False, "num_turns": 2,
                "total_cost_usd": 0.01, "usage": {{"input_tokens": 1, "output_tokens": 1}},
                "modelUsage": {{model: {{"inputTokens": 100, "outputTokens": 20, "cacheReadInputTokens": 0,
                                        "cacheCreationInputTokens": 0, "costUSD": 0.01}}}},
                "permission_denials": [], "result": "done", "structured_output": structured}}

    sigint_line = {{"type": "result", "subtype": "error_during_execution", "is_error": True}}
else:
    init = {{"type": "init", "conversation_id": "c1", "version": "1.5.24", "model": model,
            "permission_mode": flag("--mode"), "cwd": cwd, "mcp_servers": []}}

    def result(structured):
        return {{"type": "result", "status": "SUCCESS", "conversation_id": "c1", "response": "ok",
                "structured_output": structured, "num_turns": 1,
                "usage": {{"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 0,
                          "thinking_tokens": 0, "total_tokens": 120}}}}

    sigint_line = {{"type": "result", "status": "CANCELLED", "conversation_id": "c1"}}
lines = [init]
do = b.get("do", "done")
if do == "done":
    env["FAKE_WRITE_FILES"] = json.dumps(b.get("files") or {{"notes/" + card + ".txt": "work\n"}})
    lines.append(result(done))
elif do == "nochange":
    lines.append(result(done))
elif do == "blocked":
    if b.get("files"):
        env["FAKE_WRITE_FILES"] = json.dumps(b["files"])
    lines.append(result(blocked))
elif do == "nostatus":
    env["FAKE_WRITE_FILES"] = json.dumps(b.get("files") or {{"notes/" + card + ".txt": "work\n"}})
    lines.append(result(None))
elif do == "quota":
    lines.append({{"type": "rate_limit_event", "session_id": "s1", "rate_limit_info": {{
        "status": "rejected", "resetsAt": b["reset"], "utilization": 1.0, "rateLimitType": "five_hour"}}}})
    lines.append({{"type": "result", "subtype": "success", "is_error": True, "num_turns": 1,
                  "total_cost_usd": 0.0, "usage": {{"input_tokens": 0, "output_tokens": 0}},
                  "modelUsage": {{}},
                  "permission_denials": [], "result": "You've hit your session limit",
                  "api_error_status": 429}})
    env["FAKE_EXIT"] = "1"
elif do == "sleep":
    env["FAKE_SLEEP"] = str(b.get("s", 30))
    env["FAKE_SIGINT_LINE"] = json.dumps(sigint_line)
    env["FAKE_SIGINT_EXIT"] = "130"
fixture = os.path.join(COUNTS, "%s.%d.jsonl" % (card, n))
with open(fixture, "w") as f:
    for line in lines:
        f.write(json.dumps(line) + "\n")
env["FAKE_FIXTURE"] = fixture
env["FAKE_MAX_LIFETIME"] = str(float(b.get("s", 0)) + 30)
os.execve(sys.executable, [sys.executable, "-I", "-S", FAKE], env)
"""


def git_env() -> dict[str, str]:
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.invalid",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.invalid",
    }


def sh_git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=cwd, env=git_env(), capture_output=True, check=True)


class Clock:
    """The manager clock: starts at real time, moves only when a test advances it."""

    def __init__(self, start: float | None = None) -> None:
        self.t = time.time() if start is None else start

    def __call__(self) -> float:
        return self.t

    def advance(self, s: float) -> None:
        self.t += s


class Meter:
    """Fake Mac measurement: roomy unless a test sets pressure."""

    def __init__(self, clock: Clock) -> None:
        self.clock = clock
        self.h = 200 * GiB
        self.pressure = "normal"
        self.fail = False

    def __call__(self) -> MacPoint | None:
        if self.fail:
            return None
        return MacPoint(
            ts=self.clock(),
            h=self.h,
            pressure=self.pressure,
            swapin_bps=0.0,
            swapout_bps=0.0,
            swap_used=0,
            swap_growth_per_min=0.0,
            disk_free=500 * GiB,
        )

    def urgent(self) -> None:
        self.pressure, self.h = "critical", 0


class FakeSource:
    """CredentialSource with a made-up, non-secret-looking token."""

    def __init__(self) -> None:
        self.reads: list[str] = []

    def read(self, account: str) -> str | None:
        self.reads.append(account)
        return "test-oauth-value-0123456789abcdef"


class JudgeFake:
    """Stands in for proc.run inside run_judge. ``verdicts``: substring of the judge
    prompt (e.g. a card title) -> outputs in call order (the last one repeats)."""

    def __init__(self) -> None:
        self.verdicts: dict[str, list[dict[str, Any]]] = {}
        self.calls: list[tuple[str, str]] = []  # (harness, model)
        self._used: dict[str, int] = {}

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        argv = list(launch.argv)
        model = argv[argv.index("--model") + 1] if "--model" in argv else "m"
        harness = adapter.harness
        self.calls.append((harness, model))
        text = " ".join(argv)
        out = PASS_OUT
        for key, outs in self.verdicts.items():
            if key in text:
                i = self._used.get(key, 0)
                self._used[key] = i + 1
                out = outs[min(i, len(outs) - 1)]
                break
        if harness == "claude":
            evs: list[Any] = [
                Init(harness="claude", model=model, permission_mode="plan", tools=("Read", "Glob", "Grep")),
                Result(
                    harness="claude",
                    is_error=False,
                    subtype="success",
                    served_models=(model,),
                    usage=Usage(input_tokens=1000, output_tokens=50),
                    cost_usd=0.04,
                    structured=out,
                ),
            ]
        else:
            evs = [
                Init(harness="agy", model=model, permission_mode="plan"),
                Result(harness="agy", is_error=False, structured=out, served_models=(model,)),
            ]
        return RunResult(exit_code=0, events=evs, tool_calls=0, pid=4242, pgid=4242)


class World:
    """One manager home with fakes. ``create=False`` attaches to an existing one."""

    def __init__(self, root: Path, *, create: bool = True, clock: Clock | None = None) -> None:
        self.root = root
        self.paths = Paths(root / "c", root / "s")
        self.source = root / "src"
        self.bin = root / "bin"
        self.behave_file = root / "behave.json"
        self.counts = root / "counts"
        self.clock = clock or Clock()
        self.meter = Meter(self.clock)
        self.judge = JudgeFake()
        self.creds = FakeSource()
        self.r2 = LocalR2Backend()
        self.logs: list[str] = []
        self.managers: list[Manager] = []
        self.step = 31.0
        if create:
            self._create()

    # ------------------------------------------------------------------ setup

    def _create(self) -> None:
        control_init.init(self.paths)
        a = self.paths.control_file("aliases.toml")
        a.write_text(a.read_text(encoding="utf-8").replace('model = ""', f'model = "{AGY_MODEL}"'), "utf-8")
        h = self.paths.control_file("hosts.toml")
        text = h.read_text(encoding="utf-8")
        h.write_text(
            text.replace('kind = "docker_local"\nenabled = false', 'kind = "docker_local"\nenabled = true')
        )
        self.source.mkdir()
        for rel, body in BASE_FILES.items():
            p = self.source / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(body, encoding="utf-8")
        sh_git(self.source, "init", "-q", "-b", "main")
        sh_git(self.source, "add", "-A")
        sh_git(self.source, "commit", "-qm", "init")
        self.bin.mkdir()
        for harness in ("claude", "agy"):
            exe = self.bin / harness
            exe.write_text(
                LAUNCHER.format(
                    python=sys.executable,
                    harness=harness,
                    cfg=str(self.behave_file),
                    counts=str(self.counts),
                    fake=str(FAKE_CLI),
                    tools=list(R1_TOOLS),
                ),
                encoding="utf-8",
            )
            os.chmod(exe, 0o700)
        self.behave({})

    def behave(self, plan: Mapping[str, Any]) -> None:
        self.behave_file.write_text(json.dumps(plan), encoding="utf-8")

    def write_routes(self, text: str) -> None:
        self.paths.control_file("routes.toml").write_text(text, encoding="utf-8")

    def attempts_by(self, card_id: str, harness: str | None = None) -> int:
        p = self.counts / (card_id if harness is None else f"{card_id}.{harness}")
        return p.stat().st_size if p.exists() else 0

    def manager(self, **kw: Any) -> Manager:
        protected = (self.paths.config_root, self.paths.state_root)
        args: dict[str, Any] = dict(
            clock=self.clock,
            adapters={
                "claude": ClaudeAdapter(protected_dirs=protected),
                "agy": AgyAdapter(protected_dirs=protected, login_home=self.paths.agy_home(1)),
            },
            exe_for=lambda harness: str(self.bin / harness),
            credential_source=self.creds,
            r2_factory=lambda host: self.r2,
            measure=self.meter,
            tick_s=0.05,
            serve_socket=False,
            judge_run=self.judge,
            attempt_kwargs=FAST,
            source_env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LANG": "en_US.UTF-8"},
            log=self.logs.append,
            r2_timeout_s=120.0,
        )
        args.update(kw)
        m = Manager(self.paths, **args)
        self.managers.append(m)
        return m

    def start(self, **kw: Any) -> Manager:
        m = self.manager(**kw)
        m.start()
        return m

    def close(self) -> None:
        for m in self.managers:
            m.shutdown(timeout=30)

    # ------------------------------------------------------------------ ops

    def op(
        self, m: Manager, op: str, args: Mapping[str, Any] | None = None, *, verified: bool = False
    ) -> Response:
        return m.handle(make_request(op, dict(args or {})), VERIFIED if verified else HUMAN)

    def ok(
        self, m: Manager, op: str, args: Mapping[str, Any] | None = None, *, verified: bool = False
    ) -> dict:
        resp = self.op(m, op, args, verified=verified)
        assert resp.ok, (op, resp.error)
        return dict(resp.result or {})

    def apply(self, m: Manager) -> dict:
        diff = self.ok(m, "policy_diff")
        return self.ok(m, "policy_apply", {"plan_hash": diff["plan_hash"]}, verified=True)

    def goal(self, m: Manager, prompt: str = "calc에 mul을 더한다") -> str:
        """A goal that takes cards. The first goal imports the source repository, and on a
        loaded machine the import can outlast goal_add's IMPORT_WAIT_S: the answer is then
        "pending" and the goal is written when the import ends, so wait for it here (the
        manager clock does not move). Tests of the pending answer call goal_add directly."""
        res = self.ok(m, "goal_add", {"repo": str(self.source), "prompt": prompt})
        gid = res["goal_id"]
        if res.get("pending"):
            self.drive(m, lambda: store.get_goal(m.conn, gid) is not None, timeout=30, step=0.0)
        return gid

    def add_cards(self, m: Manager, goal_id: str, cards: list[dict[str, Any]]) -> list[str]:
        res = self.ok(
            m, "card_add", {"goal_id": goal_id, "cards_json": json.dumps(cards, ensure_ascii=False)}
        )
        return res["card_ids"]

    def ready(
        self, m: Manager, *slugs: str, behave: Mapping[str, Any] | None = None
    ) -> tuple[str, list[str]]:
        """Policy applied, one goal with chore cards (C00001..) and its e2e card (last)."""
        cards, plan = chores_goal(*(slugs or ("CH1",)))
        self.behave({**plan, **(behave or {})})
        self.apply(m)
        gid = self.goal(m)
        return gid, self.add_cards(m, gid, cards)

    # ------------------------------------------------------------------ driving

    def drive(
        self, m: Manager, pred: Callable[[], bool], *, timeout: float = 60.0, step: float | None = None
    ) -> None:
        """Tick, advance the manager clock, until ``pred()`` (real-time ``timeout``)."""
        end = time.monotonic() + timeout
        while True:
            m.tick()
            if pred():
                return
            if time.monotonic() > end:
                raise AssertionError("timed out; " + self.describe(m))
            self.clock.advance(self.step if step is None else step)
            time.sleep(0.02)

    def settle(self, m: Manager, *, timeout: float = 30.0) -> None:
        """Tick until no worker thread runs and nothing is queued."""
        self.drive(m, m.idle, timeout=timeout, step=0.0)
        m.tick()

    def describe(self, m: Manager) -> str:
        cards = {c.id: (c.state.value, c.hold_reason) for c in store.list_cards(m.conn)}
        evs = m.conn.execute("SELECT kind, payload FROM events ORDER BY rowid DESC LIMIT 12").fetchall()
        return (
            f"cards={cards} running={list(m.running)} waiting={m.waiting_reason} "
            f"events={[tuple(e) for e in evs]} logs={self.logs[-5:]}"
        )

    # ------------------------------------------------------------------ reading

    def card(self, m: Manager, card_id: str) -> Any:
        return store.get_card(m.conn, card_id)

    def state(self, m: Manager, card_id: str) -> CardState:
        return self.card(m, card_id).state

    def attempts(self, m: Manager, card_id: str) -> list[Any]:
        return store.list_attempts_for_card(m.conn, card_id)

    def events(self, m: Manager, kind: str) -> list[dict[str, Any]]:
        rows = m.conn.execute(
            "SELECT level, subject_ids, payload FROM events WHERE kind = ? ORDER BY rowid", (kind,)
        ).fetchall()
        return [
            {
                "level": r["level"],
                "subjects": json.loads(r["subject_ids"]),
                "payload": json.loads(r["payload"]),
            }
            for r in rows
        ]

    def main_files(self, m: Manager, repo_id: str = "R1") -> dict[str, str]:
        c = m.canonical(repo_id)
        tree = c.tree_of(c.rev_parse("refs/heads/main"))
        return {p: c.blob_text(e.oid).text for p, e in c.ls_tree(tree).items()}


# --------------------------------------------------------------------------- card files


def chore(slug: str, paths: tuple[str, ...] | None = None, title: str | None = None) -> dict[str, Any]:
    return {
        "slug": slug,
        "kind": "chore",
        "title": title or f"문서 {slug}",
        "instructions": "notes 파일을 쓴다",
        "owns_paths": list(paths or (f"notes/{slug}/**",)),
    }


def crit(*argv: str, **expect: int) -> dict[str, Any]:
    out: dict[str, Any] = {"runner": "pytest", "argv": list(argv)}
    if expect:
        out["expect"] = expect
    return out


def e2e(test_body: str, slug: str = "E2E", where: str = "tests/e2e") -> dict[str, Any]:
    """The goal's end-to-end card (intake needs exactly one per goal, §3.1)."""
    return {
        "slug": slug,
        "kind": "test",
        "end_to_end": True,
        "title": "종단 수락",
        "instructions": f"{where}/test_flow.py를 쓴다",
        "owns_paths": [f"{where}/**"],
        "acceptance": {"paths": [f"{where}/**"], "test_ids": ["test_flow"]},
        "done_criteria": [crit("pytest", where, "-q", tests_min=1)],
    }


def notes_e2e_test(*slugs: str) -> str:
    """Red on the base; green once every chore wrote its notes file."""
    body = "".join(f"    assert Path('notes/{s}/a.txt').exists()\n" for s in slugs)
    return f"from pathlib import Path\n\n\ndef test_flow():\n{body}"


def chores_goal(
    *slugs: str, where: str = "tests/e2e", first: int = 1
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Chore cards (ids from C<first>) writing notes/<slug>/a.txt, then the e2e card; and their
    behaviours."""
    cards = [chore(s) for s in slugs] + [e2e(notes_e2e_test(*slugs), where=where)]
    behave: dict[str, Any] = {
        f"C{first + i:05d}": [{"do": "done", "files": {f"notes/{s}/a.txt": "work\n"}}]
        for i, s in enumerate(slugs)
    }
    behave[f"C{first + len(slugs):05d}"] = [
        {"do": "done", "files": {f"{where}/test_flow.py": notes_e2e_test(*slugs)}}
    ]
    return cards, behave


def mul_cards() -> list[dict[str, Any]]:
    """A test card writing tests/acceptance/test_mul.py and a build card adding mul."""
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "mul 수락 테스트",
            "instructions": "tests/acceptance/test_mul.py에 mul 테스트를 쓴다",
            "owns_paths": ["tests/acceptance/**"],
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul 구현",
            "instructions": "calc.py에 mul을 더한다",
            "owns_paths": ["calc.py"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/**"],
                "test_ids": ["test_mul", "test_mul_zero"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
    ]


def wait_for(pred: Callable[[], bool], timeout: float = 15.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.05)
    return pred()
