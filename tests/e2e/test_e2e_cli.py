"""§14 P1a: '사람이 orch와 orch stop만 쳐서 ...' end to end (DESIGN §11.2, §18.1, §19.2).

A live Manager serves the real human socket (HumanServer, IdentityGate) on a short
/tmp path. The person's side is the real CLI code: the setup guide, the home screen
state machine with the production Backend and HumanClient, and `orch stop` as its own
process. Only the terminal is scripted: keys come from a script, and the identity code
is read from what the gate wrote "to the terminal" and typed back. The manager ticks
on the test thread; the CLI runs on a background thread.
"""

from __future__ import annotations

import io
import json
import os
import sys
import time
from collections.abc import Callable
from functools import partial
from typing import Any

import pytest

from cli_fakes import Clock, FakeIO, FakeTerm, Line, terminal_table
from e2e.harness import (
    FAKE_TTY,
    Bg,
    CodeWriter,
    E2EWorld,
    group_gone,
    orch_process,
    permissive_peer,
    pid_gone,
)
from orch import owner_names
from orch.cli import commands
from orch.cli.context import Context
from orch.cli.home import HomeScreen
from orch.cli.setup import AgyLoginCheck, CliCheck, SetupGuide, load_state, needs_setup
from orch.human.identity import IdentityGate
from orch.human.render import todo_items
from orch.human.server import HumanServer
from orch.manager import core
from orch.model import CardState, GoalState
from orch.owner_names import OwnerNames
from orch.store import repo as store
from test_manager_fakes import FakeSource, chores_goal

ENTER = b"\r"
SLEEP = {"do": "sleep", "s": 60}
#: A chore writing conftest.py outside its owns: a counted nonexec FAIL every time.
BAD = {"do": "done", "files": {"conftest.py": "import os\n"}}


def paste(text: str) -> bytes:
    return b"\x1b[200~" + text.encode() + b"\x1b[201~"


class LiveTerm(FakeTerm):
    """FakeTerm whose script may hold zero-argument callables, evaluated when the key is
    read: the key that depends on what the home screen shows right then."""

    def poll(self, timeout: float | None) -> bytes:
        if self.script and callable(self.script[0]):
            self.script[0] = self.script[0]()
        return super().poll(timeout)


class Keychain(FakeSource):
    """The credential source: empty until the person's `security` run stores a token."""

    TOKEN = "test-keychain-value-fedcba9876543210"

    def __init__(self) -> None:
        super().__init__()
        self.token: str | None = None
        self.security: list[list[str]] = []

    def read(self, account: str) -> str | None:
        self.reads.append(account)
        return self.token

    def run_attached(self, argv: Any) -> int:
        """Stands in for running macOS `security` on the person's terminal."""
        self.security.append(list(argv))
        self.token = self.TOKEN
        return 0


def refuse(*args: Any, **kw: Any) -> Any:
    raise AssertionError(f"the e2e CLI must not start launchctl, security or a manager: {args!r}")


def cli_ctx(world: E2EWorld, clock: Callable[[], float], **kw: Any) -> Context:
    """The production Context, minus the real terminal, launchctl and process starts."""
    return Context(
        paths=world.paths,
        out=io.StringIO(),
        err=io.StringIO(),
        clock=clock,
        sleep=lambda s: None,
        cwd=lambda: str(world.source),
        interactive=lambda: True,
        open_tty=lambda: None,
        run_attached=kw.pop("run_attached", refuse),
        launchd_run=refuse,
        popen=refuse,
        python=sys.executable,
        environ={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(world.root)},
        process_table=kw.pop("process_table", terminal_table),
        **kw,
    )


def start_live(world: E2EWorld, monkeypatch: pytest.MonkeyPatch, **kw: Any) -> tuple[Any, CodeWriter]:
    """A manager serving the human socket with a real IdentityGate (codes go to ``writer``)."""
    monkeypatch.setattr(core, "HumanServer", partial(HumanServer, tty_of_pid=lambda pid: FAKE_TTY))
    writer = CodeWriter()
    m = world.start(
        serve_socket=True, identity=IdentityGate(time.time, writer), peer_check=permissive_peer, **kw
    )
    return m, writer


def todo(screen_of: Callable[[], HomeScreen], kind: str) -> Callable[[], bytes]:
    """The digit of the first '지금 할 일' row of ``kind`` on the screen right now."""

    def key() -> bytes:
        kinds = [i.kind for i in todo_items(screen_of().view)]
        assert kind in kinds, (kind, kinds)
        return str(kinds.index(kind) + 1).encode()

    return key


def home(world: E2EWorld, m: Any, script: list[Any], *, timeout: float = 60.0) -> tuple[HomeScreen, LiveTerm]:
    """One `orch` home-screen session: runs until its script is used up or it quits."""
    clock = Clock()
    term = LiveTerm([], clock=clock)
    ctx = cli_ctx(world, clock)
    screen = HomeScreen(term, ctx.backend(tty=term), clock=clock, cwd=ctx.cwd, color=False)
    term.script = [s(lambda: screen) if isinstance(s, TodoKey) else s for s in script]

    def run() -> None:
        while term.script and not screen.done:
            screen.step()

    bg = Bg(run)
    world.drive(m, bg.done, timeout=timeout, step=0.0)
    bg.result()
    return screen, term


class TodoKey:
    def __init__(self, kind: str) -> None:
        self.kind = kind

    def __call__(self, screen_of: Callable[[], HomeScreen]) -> Callable[[], bytes]:
        return todo(screen_of, self.kind)


def run_orch_stop(world: E2EWorld, m: Any | None) -> tuple[int, str, str]:
    """`orch stop` as its own process; the manager (if any) keeps ticking meanwhile."""
    p = orch_process(world, "stop")
    try:
        if m is not None:
            world.drive(m, lambda: p.poll() is not None, timeout=60, step=0.0)
        out, err = p.communicate(timeout=60)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(10)
    return p.returncode, out, err


def live_workers(world: E2EWorld) -> list[dict]:
    return [p for p in world.procs() if p["role"] == "worker" and not pid_gone(p["pid"])]


# --------------------------------------------------------------------------- setup + home


@pytest.mark.slow
def test_setup_guide_then_a_goal_and_its_card_file_from_the_home_screen(short_world: E2EWorld, monkeypatch):
    """§18.1: the first `orch` runs the setup guide (token through `security`, control files
    applied with the identity code); then the home screen takes a goal and its card file,
    and the cards merge with no further op. The workers use the token the person stored."""
    world = short_world
    keychain = Keychain()
    world.creds = keychain
    m, writer = start_live(world, monkeypatch)
    assert needs_setup(world.paths) and m.config is None

    # token Enter, issue date Enter (today); agy login and CLI versions checked (no answer);
    # launchd n (the manager is up); policy Enter, code
    answers: list[Any] = ["", "", "n", ENTER, Line(writer.code)]
    guide_io = FakeIO(answers)
    ctx = cli_ctx(world, Clock(), run_attached=keychain.run_attached)
    deps = commands._setup_deps(ctx, guide_io)
    # The free checks (agy usage; gh, git config, scutil) start through ctx.popen, which
    # refuses here: they get fakes, and the refusing popen stays as the guard.
    agy_checks: list[int] = []
    deps.check_agy = lambda: agy_checks.append(1) or AgyLoginCheck("ok")
    deps.check_cli = lambda h: CliCheck(h, "ok", "1.0.0", f"{h} 1.0.0")  # DN-27, no process
    deps.detect_names = lambda: OwnerNames(kind="github", name="example-owner", via="gh")
    guide = SetupGuide(world.paths, guide_io, deps)
    bg = Bg(guide.run)
    world.drive(m, bg.done, timeout=60, step=0.0)
    assert bg.result() is True, guide_io.text()
    assert guide_io.answers == []
    assert not needs_setup(world.paths)
    assert agy_checks == [1] and load_state(world.paths)["agy_login"] == "done"
    local = owner_names.load_local(world.paths)
    assert local is not None and local.label_prefix == "io.github.example-owner"
    (argv,) = keychain.security
    assert os.path.basename(argv[0]) == "security" and "add-generic-password" in argv
    assert keychain.token and keychain.token not in " ".join(argv)  # the token never was an argument
    assert world.events(m, "cred_added") and world.events(m, "policy_applied")
    assert m.config is not None and m.config.offerings()
    assert writer.writes and all(path == FAKE_TTY for path, _ in writer.writes)

    cards, plan = chores_goal("H1")
    world.behave(plan)
    card_file = world.root / "cards.json"
    card_file.write_text(json.dumps(cards, ensure_ascii=False), encoding="utf-8")
    goal = "notes에 H1 메모를 남긴다"
    screen, _ = home(
        world,
        m,
        [b"g", b"1", ENTER, paste(goal), ENTER, ENTER]  # 목표 -> 새 목표, repo = cwd, text, confirm
        + [TodoKey("card_file"), paste(str(card_file)), ENTER, ENTER, b"q"],
    )
    assert screen.done and screen.outcome == "ok", screen.message
    (g,) = store.list_goals(m.conn)
    assert g.prompt == goal
    world.drive(m, lambda: store.get_goal(m.conn, g.id).state is GoalState.DONE, timeout=90)
    assert {c.state for c in store.list_cards(m.conn)} == {CardState.MERGED}
    claude_envs = [env for name, env in world.envs().items() if name.startswith("claude-")]
    assert claude_envs and {env["CLAUDE_CODE_OAUTH_TOKEN"] for env in claude_envs} == {Keychain.TOKEN}


# --------------------------------------------------------------------------- orch stop, resume


@pytest.mark.slow
def test_orch_stop_stops_everything_and_only_a_verified_resume_restarts(short_world: E2EWorld, monkeypatch):
    """§11.2: `orch stop` stops every attempt (not counted) and records a full stop; the home
    screen's first '지금 할 일' row resumes with the identity code, and the cards finish."""
    world = short_world
    m, writer = start_live(world, monkeypatch)
    cards, plan = chores_goal("S1", "S2")
    world.behave({cid: [SLEEP, *done] for cid, done in plan.items()})
    world.apply(m)
    gid = world.goal(m)
    cids = world.add_cards(m, gid, cards)
    world.drive(m, lambda: len(live_workers(world)) >= 3, timeout=60)
    pgids = {ra.pgid for ra in m.running.values()}

    rc, out, err = run_orch_stop(world, m)
    assert rc == 0, (out, err)
    world.drive(m, lambda: not m.running, timeout=60, step=0.0)
    assert m.full_stop()
    assert all(group_gone(g) for g in pgids if g) and not live_workers(world)
    for cid in cids:
        assert world.state(m, cid) is CardState.STOPPED
        assert all(not a.counts_as_failure for a in world.attempts(m, cid))
        assert store.get_lineage(m.conn, world.card(m, cid).lineage_id).strikes == 0
    before = len(m.conn.execute("SELECT id FROM attempts").fetchall())
    for _ in range(10):  # nothing starts while stopped
        world.clock.advance(31)
        m.tick()
    assert len(m.conn.execute("SELECT id FROM attempts").fetchall()) == before

    screen, _ = home(world, m, [TodoKey("resume_all"), b"1", ENTER, Line(writer.code), b"q"])
    assert screen.done and screen.outcome == "ok", screen.message
    assert not m.full_stop() and world.events(m, "resumed")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    assert all(world.state(m, c) is CardState.MERGED for c in cids)


@pytest.mark.slow
def test_orch_stop_with_the_manager_down_is_honoured_by_the_next_manager(short_world: E2EWorld, monkeypatch):
    """§11.2: no manager answers, so `orch stop` leaves the stop-request file (exit 3). The
    next manager records a full stop before anything runs; a wrong code lifts nothing;
    the right code does."""
    world = short_world
    rc, out, err = run_orch_stop(world, None)
    assert rc == commands.EXIT_UNAVAILABLE, (out, err)
    assert world.paths.stop_request.is_file()

    m, writer = start_live(world, monkeypatch)
    m.tick()
    assert m.full_stop() and not world.paths.stop_request.exists()
    cards, plan = chores_goal("D1")
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cids = world.add_cards(m, gid, cards)
    for _ in range(10):
        world.clock.advance(31)
        m.tick()
    assert not m.conn.execute("SELECT id FROM attempts").fetchall()
    assert all(world.state(m, c) is not CardState.RUNNING for c in cids)

    screen, term = home(world, m, [TodoKey("resume_all"), b"1", ENTER, *[Line("ZZZZZZ")] * 3, b"q"])
    assert screen.outcome == "failed" and m.full_stop()
    assert not world.events(m, "resumed")
    screen, _ = home(world, m, [TodoKey("resume_all"), b"1", ENTER, Line(writer.code), b"q"])
    assert screen.outcome == "ok", screen.message
    assert not m.full_stop()
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)


# --------------------------------------------------------------------------- holds, control files


@pytest.mark.slow
def test_three_counted_failures_hold_and_the_home_todo_releases_them(short_world: E2EWorld, monkeypatch):
    """§5, §18.1: three counted failures hold the lineage (a HIGH event, a '결정 필요' row);
    '지금 할 일' -> 보류 해제 with the identity code lets the card run again and merge."""
    world = short_world
    m, writer = start_live(world, monkeypatch)
    cards, plan = chores_goal("U1")
    plan["C00001"] = [BAD, BAD, BAD, *plan["C00001"]]
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid, _ = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=90)
    lin = store.get_lineage(m.conn, world.card(m, cid).lineage_id)
    assert lin.held and lin.strikes == 3
    assert any(e["level"] == "high" for e in world.events(m, "held"))

    screen, term = home(world, m, [TodoKey("unhold"), b"1", ENTER, Line(writer.code), b"q"])
    assert screen.outcome == "ok", screen.message
    assert "3연속" in term.text()  # the row the person picked
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    assert world.state(m, cid) is CardState.MERGED and len(world.attempts(m, cid)) == 4


ROUTES_EDIT = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }]
[roles.chore]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "low" }]
"""


@pytest.mark.slow
def test_a_routes_edit_is_applied_from_the_home_screen_with_the_identity_code(
    short_world: E2EWorld, monkeypatch
):
    """§19.2: the person edits routes.toml; '지금 할 일' shows the unapplied change, the diff
    page applies it with the identity code, and the next chore runs on the new route."""
    world = short_world
    m, writer = start_live(world, monkeypatch)
    world.apply(m)
    applied = len(world.events(m, "policy_applied"))
    world.write_routes(ROUTES_EDIT)

    screen, term = home(world, m, [TodoKey("policy_apply"), b"1", ENTER, Line(writer.code), b"q"])
    assert screen.outcome == "ok", screen.message
    assert "routes.toml" in term.text()  # the diff page showed the file
    assert len(world.events(m, "policy_applied")) == applied + 1
    assert world.ok(m, "policy_diff")["changed"] is False

    cards, plan = chores_goal("RT9")
    world.behave(plan)
    gid = world.goal(m)
    cid, _ = world.add_cards(m, gid, cards)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    (att,) = world.attempts(m, cid)
    assert att.offering_id == "agy.google_plan.default.low"
