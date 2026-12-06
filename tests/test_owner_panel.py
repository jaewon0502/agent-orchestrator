"""Owner decision 2 (2026-12-06): the Claude desktop app's terminal panel.

orch runs from a terminal the person opened (Rex, Terminal). A terminal inside an
agent host app (the Claude desktop app, which its AI can type into) gets the status
summary, the home board and `orch stop` only (STOP_ONLY); anything under an agent CLI
stays DENY. Refusals carry a Korean reason to the client and are handed to the
manager as rate-limited events; `orch stop` from a DENY terminal never leaves the
stop-request file.

Process tables are synthetic (pids, users and paths made up). Sockets are real, on a
short /tmp path; the peer check, terminal and clock are injected.
"""

from __future__ import annotations

import contextlib
import os
import socket
import time
from collections.abc import Iterator
from types import SimpleNamespace

import pytest

from cli_fakes import (
    CLAUDE_APP_PANEL,
    CLAUDE_CLI_ABOVE,
    Clock,
    FakeClient,
    FakeTerm,
    err_of,
    make_ctx,
    no_agent,
    out_of,
    short_paths,
    terminal_table,
)
from orch.cli.backend import EXIT_FAILED, EXIT_OK, EXIT_UNAVAILABLE, Backend
from orch.cli.commands import local_refusal, run
from orch.cli.home import HomeScreen
from orch.human import protocol as p
from orch.human import server as server_mod
from orch.human.client import ENTER_PROMPT_KO, HumanClient, HumanError, PeerRefused
from orch.human.protocol import ErrorCode, Op, validate_args
from orch.human.render import DecisionView, TopView
from orch.human.server import REFUSAL_EVENT_INTERVAL_S, HumanServer, PeerContext, Refusal, refusal_ko
from orch.peercheck import (
    PeerIdentity,
    PeerLevel,
    PeerVerdict,
    ProcessTableError,
    ProcRow,
    check_human_peer,
)
from orch.store.db import migrate, open_db

UID = 501
MANAGER_PID = 900
T0 = 2_000_000.0

CLAUDE_APP = "/Applications/Claude.app/Contents/MacOS/Claude"
PLUGIN_HELPER = (
    "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Plugin).app/Contents/MacOS/"
    "Claude Helper (Plugin) --type=utility --utility-sub-type=node.mojom.NodeService"
    " --user-data-dir=/Users/dev/Library/Application Support/Claude"
)
DISCLAIMER = "/Applications/Claude.app/Contents/Helpers/disclaimer --pgroup -- claude"
#: The desktop app's own claude CLI: outside Contents/MacOS and Contents/Frameworks.
DESKTOP_CLI = (
    "/Users/dev/Library/Application Support/Claude/claude-code/2.1.400/claude --output-format stream-json"
)
ORCH = "/usr/bin/python3 /Users/dev/.local/bin/orch"


def row(pid, ppid, *, pgid=None, tty="ttys009", comm="zsh", args=None, tpgid=None, uid=UID):
    return ProcRow(
        pid=pid,
        ppid=ppid,
        pgid=pid if pgid is None else pgid,
        uid=uid,
        tty=tty,
        comm=comm,
        args=comm if args is None else args,
        tpgid=tpgid,
    )


def table_of(*rows):
    return {r.pid: r for r in rows}


def human(pid, table, **kw):
    kw.setdefault("my_uid", UID)
    kw.setdefault("manager_pid", MANAGER_PID)
    return check_human_peer(PeerIdentity(pid=pid, uid=UID), table=table, **kw)


def launchd():
    return row(1, 0, uid=0, tty=None, comm="launchd", args="/sbin/launchd")


def claude_app():
    return row(5000, 1, tty=None, comm="Claude", args=CLAUDE_APP)


def panel_table(*, orch_tty="ttys009", fg=5110):
    """Claude main (ppid 1) -> panel login shell (tty, foreground) -> orch."""
    return table_of(
        launchd(),
        claude_app(),
        row(5100, 5000, comm="zsh", args="-zsh", tty=orch_tty, tpgid=fg),
        row(5110, 5100, comm="Python", args=ORCH, tty=orch_tty, tpgid=fg),
    )


# --------------------------------------------------------------------------- peer levels


def test_panel_shell_under_claude_app_is_stop_only():
    v = human(5110, panel_table())
    assert v.level is PeerLevel.STOP_ONLY
    assert v.reasons == ("agent_host_app:pid=5000,name=Claude",)
    assert v.agent == "Claude" and v.code == "agent_host_app" and not v.can_operate


def test_panel_shell_under_claude_helper_is_host_app():
    t = table_of(
        launchd(),
        claude_app(),
        row(5050, 5000, pgid=5000, tty=None, comm="Claude Helper (P", args=PLUGIN_HELPER),
        row(5100, 5050, comm="zsh", args="-zsh", tpgid=5110),
        row(5110, 5100, comm="Python", args=ORCH, tpgid=5110),
    )
    v = human(5110, t)
    assert v.level is PeerLevel.STOP_ONLY
    assert v.reasons == ("agent_host_app:pid=5050,name=Claude", "agent_host_app:pid=5000,name=Claude")


def test_claude_cli_under_the_app_is_still_deny():
    """Claude -> disclaimer -> claude (CLI outside MacOS/Frameworks) -> zsh -> orch."""
    t = table_of(
        launchd(),
        claude_app(),
        row(5020, 5000, pgid=5020, tty=None, comm="disclaimer", args=DISCLAIMER),
        row(5021, 5020, pgid=5020, tty=None, comm="claude", args=DESKTOP_CLI),
        row(5030, 5021, comm="zsh", args="/bin/zsh -l", tpgid=5040),
        row(5040, 5030, comm="Python", args=ORCH, tpgid=5040),
    )
    v = human(5040, t)
    assert v.level is PeerLevel.DENY
    assert v.reasons == ("agent_cli_ancestor:pid=5021,name=claude",)
    assert v.agent == "claude" and v.code == "agent_cli_ancestor"


def test_panel_rules_combine_to_the_more_restrictive_level():
    # Not the terminal's foreground group: READONLY beats STOP_ONLY, every reason kept.
    v = human(5110, panel_table(fg=5100))
    assert v.level is PeerLevel.READONLY
    assert v.reasons == (
        "not_terminal_foreground:pgid=5110,tpgid=5100",
        "agent_host_app:pid=5000,name=Claude",
    )
    assert v.code == "not_terminal_foreground"
    # No controlling terminal: READONLY.
    assert human(5110, panel_table(orch_tty=None)).level is PeerLevel.READONLY
    # Cut ancestry: READONLY.
    t = panel_table()
    del t[1]
    assert human(5110, t).level is PeerLevel.READONLY
    # A manager-spawned group in the chain: DENY beats STOP_ONLY.
    v = human(5110, panel_table(), manager_spawned_pgids=frozenset({5100}))
    assert v.level is PeerLevel.DENY and v.reasons == ("manager_spawned_pgid:pid=5100,pgid=5100",)
    # Another uid: DENY.
    v = check_human_peer(PeerIdentity(pid=5110, uid=502), table=panel_table(), my_uid=UID, manager_pid=1)
    assert v.level is PeerLevel.DENY


def test_rex_or_terminal_is_operate():
    t = table_of(
        launchd(),
        row(300, 1, tty=None, comm="Rex", args="/Applications/Rex.app/Contents/MacOS/Rex"),
        row(5100, 300, comm="zsh", args="-zsh", tpgid=5110),
        row(5110, 5100, comm="Python", args=ORCH, tpgid=5110),
    )
    assert human(5110, t) == PeerVerdict(PeerLevel.OPERATE)


# --------------------------------------------------------------------------- reasons


def test_reason_texts():
    cli = refusal_ko(PeerLevel.DENY, ("agent_cli_ancestor:pid=1,name=claude",), "claude")
    assert "AI 에이전트(claude)" in cli and "직접 연 터미널" in cli
    host = refusal_ko(PeerLevel.STOP_ONLY, ("agent_host_app:pid=1,name=Claude",), "Claude")
    assert host == (
        "이 터미널은 AI가 직접 입력할 수 있는 앱(Claude) 안에 있어 상태 보기와 orch stop만 됩니다."
        " 다른 명령은 따로 연 터미널에서 치세요"
    )
    assert "관리 프로그램을 조작할 수 없습니다" in refusal_ko(
        PeerLevel.DENY, ("uid_mismatch:peer=1,manager=2",)
    )
    assert "제어 터미널" in refusal_ko(PeerLevel.READONLY, ("no_controlling_tty",))
    assert "백그라운드" in refusal_ko(PeerLevel.READONLY, ("not_terminal_foreground:pgid=1,tpgid=2",))
    # Names come from the process table: control characters never reach the message.
    dirty = refusal_ko(PeerLevel.STOP_ONLY, ("agent_host_app:pid=1,name=x",), "Cl\x1b]52;c;eA==\x07aude")
    assert "\x1b" not in dirty and "\x07" not in dirty


# --------------------------------------------------------------------------- server


def peer(level: PeerLevel, *reasons: str, agent: str | None = None):
    def check(conn):
        return PeerIdentity(pid=4242, uid=os.getuid()), PeerVerdict(level, tuple(reasons), agent)

    return check


STOP_ONLY_PEER = peer(PeerLevel.STOP_ONLY, "agent_host_app:pid=5000,name=Claude", agent="Claude")
DENY_PEER = peer(PeerLevel.DENY, "agent_cli_ancestor:pid=5021,name=claude", agent="claude")


def board() -> TopView:
    return TopView(now=T0, merged=1, running=0, judging=0, merge_queue=0)


@contextlib.contextmanager
def serving(paths, peer_check, *, clock=None, view: TopView | None = None) -> Iterator[SimpleNamespace]:
    calls: list[tuple[p.Request, PeerContext]] = []
    refusals: list[Refusal] = []

    def handler(req, ctx):
        calls.append((req, ctx))
        if req.op in (Op.STATUS, Op.TOP):
            return p.ok(req.id, {"view": (view or board()).to_dict()})
        if req.op is Op.STOP:
            return p.ok(req.id, {"scope": "all", "target": None, "attempts": 1})
        return p.ok(req.id, {})

    srv = HumanServer(
        paths.human_socket,
        handler,
        peer_check=peer_check,
        identity=None,
        tty_of_pid=lambda pid: "/dev/ttys901",
        on_refusal=refusals.append,
        clock=clock or Clock(100.0),
    )
    srv.start()
    try:
        yield SimpleNamespace(srv=srv, calls=calls, refusals=refusals, path=srv.path)
    finally:
        srv.close()


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


def test_stop_only_terminal_gets_board_and_stop(paths):
    with serving(paths, STOP_ONLY_PEER) as s:
        c = HumanClient(s.path)
        status = c.call(Op.STATUS)
        assert "view" in status and "앱(Claude)" in status[p.LIMIT_NOTE_KEY]
        assert p.LIMIT_NOTE_KEY in c.call(Op.TOP)
        assert c.call(Op.STOP) == {"scope": "all", "target": None, "attempts": 1}
        assert [r.op for r, _ in s.calls] == [Op.STATUS, Op.TOP, Op.STOP]
        assert all(ctx.level is PeerLevel.STOP_ONLY and ctx.agent == "Claude" for _, ctx in s.calls)
        assert s.refusals == []


@pytest.mark.parametrize(
    ("op", "args"),
    [
        ("pause", {}),
        ("events", {}),
        ("goal_list", {}),
        ("resume", {}),
        ("unhold", {"target": "L1"}),
        ("policy_apply", {"plan_hash": "a" * 64}),
    ],
)
def test_stop_only_terminal_refuses_everything_else(paths, op, args):
    with serving(paths, STOP_ONLY_PEER) as s:
        with pytest.raises(PeerRefused) as ei:
            HumanClient(s.path).call(op, args)
        assert ei.value.code == ErrorCode.STOP_ONLY
        assert "앱(Claude)" in ei.value.message_ko and "orch stop만" in ei.value.message_ko
        assert s.calls == []  # never reached the manager, and no identity challenge either
        assert s.refusals == [Refusal("agent_host_app", PeerLevel.STOP_ONLY, op, "Claude")]


def test_deny_terminal_gets_the_reason(paths):
    with serving(paths, DENY_PEER) as s:
        with pytest.raises(PeerRefused) as ei:
            HumanClient(s.path).call(Op.STATUS)
        assert ei.value.code == ErrorCode.DENIED and isinstance(ei.value, HumanError)
        assert "AI 에이전트(claude)" in ei.value.message_ko
        assert s.calls == []
        [rec] = s.refusals
        assert rec.payload() == {
            "reason": "agent_cli_ancestor",
            "level": "deny",
            "op": "status",
            "name": "claude",
        }
        assert rec.denied


def test_refusal_events_are_rate_limited(paths):
    clock = Clock(100.0)
    with serving(paths, STOP_ONLY_PEER, clock=clock) as s:
        c = HumanClient(s.path)
        for _ in range(3):
            with pytest.raises(PeerRefused):
                c.call(Op.PAUSE)
        assert [r.op for r in s.refusals] == ["pause"]
        with pytest.raises(PeerRefused):
            c.call(Op.EVENTS)  # another op: its own event
        assert [r.op for r in s.refusals] == ["pause", "events"]
        clock.t += REFUSAL_EVENT_INTERVAL_S - 1
        with pytest.raises(PeerRefused):
            c.call(Op.PAUSE)
        assert len(s.refusals) == 2
        clock.t += 1
        with pytest.raises(PeerRefused):
            c.call(Op.PAUSE)
        assert [r.op for r in s.refusals] == ["pause", "events", "pause"]


def test_refusal_keys_are_bounded(paths):
    clock = Clock(100.0)
    with serving(paths, STOP_ONLY_PEER, clock=clock) as s:
        n = server_mod._REFUSAL_KEYS_MAX
        line = p.encode_request(p.make_request(Op.PAUSE))

        def ctx(i):
            reasons = ("agent_host_app:pid=1,name=x",)
            return PeerContext(4242, os.getuid(), PeerLevel.STOP_ONLY, reasons, agent=f"App{i}")

        for i in range(n + 1):
            resp = s.srv.handle_line(line, ctx(i))
            assert resp.error is not None and resp.error.code == ErrorCode.STOP_ONLY  # always answered
        assert len(s.refusals) == n  # full: the extra key is dropped, the map does not grow
        clock.t += REFUSAL_EVENT_INTERVAL_S
        s.srv.handle_line(line, ctx(n + 1))  # stale keys are pruned first
        assert len(s.refusals) == n + 1 and s.refusals[-1].name == f"App{n + 1}"


def test_unreadable_request_from_deny_terminal_is_still_noted(paths):
    with serving(paths, DENY_PEER) as s:
        ctx = PeerContext(
            4242, os.getuid(), PeerLevel.DENY, ("agent_cli_ancestor:pid=1,name=claude",), agent="claude"
        )
        resp = s.srv.handle_line(b"garbage\n", ctx)
        assert resp.error is not None and resp.error.code == ErrorCode.DENIED
        assert s.refusals == [Refusal("agent_cli_ancestor", PeerLevel.DENY, None, "claude")]


def test_failing_refusal_callback_does_not_break_the_answer(paths):
    def boom(rec):
        raise RuntimeError("db closed")

    with serving(paths, DENY_PEER) as s:
        s.srv._on_refusal = boom
        with pytest.raises(PeerRefused):
            HumanClient(s.path).call(Op.STATUS)


# --------------------------------------------------------------------------- CLI


def _db(paths) -> None:
    paths.ensure()
    conn = open_db(paths.db)
    migrate(conn)
    conn.close()


def test_orch_status_from_deny_terminal_shows_the_reason(paths):
    _db(paths)
    with serving(paths, DENY_PEER):
        ctx = make_ctx(paths)
        assert run(["status"], ctx) == EXIT_OK  # the board comes from the DB
    err = err_of(ctx)
    assert "AI 에이전트(claude)" in err and "DB에서 읽은 값" in err
    assert "응답을 읽지 못했습니다" not in err


def test_orch_status_from_deny_terminal_without_db(paths):
    with serving(paths, DENY_PEER):
        ctx = make_ctx(paths)
        run(["status"], ctx)
    err = err_of(ctx)
    assert "AI 에이전트(claude)" in err and "응답을 읽지 못했습니다" not in err


def test_orch_status_from_panel_shows_the_limit(paths):
    with serving(paths, STOP_ONLY_PEER):
        ctx = make_ctx(paths)
        assert run(["status"], ctx) == EXIT_OK
    assert "앱(Claude)" in err_of(ctx) and out_of(ctx)


def test_orch_stop_from_panel_works(paths):
    with serving(paths, STOP_ONLY_PEER) as s:
        ctx = make_ctx(paths)
        assert run(["stop"], ctx) == EXIT_OK
    assert [r.op for r, _ in s.calls] == [Op.STOP]
    assert s.calls[0][0].args == validate_args(Op.STOP, {"scope": "all"})
    assert not os.path.lexists(paths.stop_request)


def test_orch_stop_from_deny_terminal_fails_without_stop_file(paths):
    with serving(paths, DENY_PEER) as s:
        ctx = make_ctx(paths)
        assert run(["stop"], ctx) == EXIT_FAILED
    assert "AI 에이전트(claude)" in err_of(ctx)
    assert s.calls == []
    assert not os.path.lexists(paths.stop_request)  # no fallback: the manager answered


def test_backend_stop_outcome_from_deny_terminal(paths):
    with serving(paths, DENY_PEER):
        b = Backend(
            paths, lambda t: HumanClient(paths.human_socket, timeout=t), clock=Clock(T0), own_agent=no_agent
        )
        out = b.request_stop()
    assert not out.ok and out.code == EXIT_FAILED and out.stop_file is None
    assert "AI 에이전트(claude)" in out.message_ko


def test_orch_stop_under_an_agent_cli_leaves_no_file_when_no_manager_answers(paths):
    """SP-3: no manager answers, so the CLI checks its own ancestry before leaving the
    stop-request file (which the next manager applies unchecked): under an agent CLI it
    refuses like the manager would."""
    ctx = make_ctx(paths, process_table=lambda: terminal_table(*CLAUDE_CLI_ABOVE))
    assert run(["stop"], ctx) == EXIT_FAILED
    assert "AI 에이전트(claude)" in err_of(ctx)
    assert not os.path.lexists(paths.stop_request)


@pytest.mark.parametrize("code", [ErrorCode.BUSY.value, ErrorCode.INTERNAL.value])
def test_orch_stop_under_an_agent_cli_leaves_no_file_when_the_manager_is_busy(paths, code):
    client = FakeClient({"stop": HumanError(code, "바쁩니다")})
    ctx = make_ctx(paths, client=client, process_table=lambda: terminal_table(*CLAUDE_CLI_ABOVE))
    assert run(["stop"], ctx) == EXIT_FAILED
    assert "AI 에이전트(claude)" in err_of(ctx)
    assert not os.path.lexists(paths.stop_request)


def test_orch_stop_from_the_panel_with_no_manager_leaves_the_file(paths):
    ctx = make_ctx(paths, process_table=lambda: terminal_table(*CLAUDE_APP_PANEL))
    assert run(["stop"], ctx) == EXIT_UNAVAILABLE
    assert paths.stop_request.is_file()


def test_orch_stop_whose_self_check_cannot_run_still_leaves_the_file(paths):
    def broken() -> dict:
        raise ProcessTableError("ps exited 1")

    ctx = make_ctx(paths, process_table=broken)
    assert run(["stop"], ctx) == EXIT_UNAVAILABLE
    assert paths.stop_request.is_file()  # a stop is never lost to a failing check


def test_a_silent_deny_peer_frees_its_slot_quickly(paths):
    """SP-3: a refused peer that sends nothing is closed after DENY_READ_TIMEOUT_S, not
    READ_TIMEOUT_S, so it cannot hold the connection slots and make stops BUSY."""
    srv = HumanServer(
        paths.human_socket,
        lambda req, ctx: p.ok(req.id, {}),
        peer_check=DENY_PEER,
        identity=None,
        tty_of_pid=lambda pid: "/dev/ttys901",
        clock=Clock(100.0),
        read_timeout=30.0,
        max_connections=1,
    )
    srv.start()
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
            c.settimeout(20.0)
            c.connect(str(srv.path))
            t0 = time.monotonic()
            assert c.recv(1) == b""  # closed by the server
            assert time.monotonic() - t0 < server_mod.DENY_READ_TIMEOUT_S + 5.0
    finally:
        srv.close()


class _Reached(Exception):
    pass


def _no_local_step(*a, **kw):
    raise AssertionError(f"no local step may run from this terminal: {a!r}")


@pytest.mark.parametrize(
    ("above", "needle"), [(CLAUDE_APP_PANEL, "앱(Claude)"), (CLAUDE_CLI_ABOVE, "AI 에이전트(claude)")]
)
def test_setup_guide_does_not_start_in_the_panel_or_under_an_agent(paths, above, needle):
    """M2: the guide's steps (token into the keychain, LaunchAgents, starting the manager)
    reach no manager, so the CLI checks its own terminal before opening the guide."""
    ctx = make_ctx(
        paths,
        interactive=True,
        client=FakeClient(down=True),
        process_table=lambda: terminal_table(*above),
        run_attached=_no_local_step,
        launchd_run=_no_local_step,
        popen=_no_local_step,
    )
    ctx.open_tty = _no_local_step  # type: ignore[method-assign]
    assert run([], ctx) == EXIT_UNAVAILABLE
    assert "설정 안내를 열지 않았습니다" in err_of(ctx) and needle in err_of(ctx)
    assert not paths.state_root.exists() or not any(paths.state_root.iterdir())


def test_setup_guide_starts_from_a_terminal_the_person_opened(paths):
    ctx = make_ctx(paths, interactive=True, client=FakeClient(down=True))

    def reached():
        raise _Reached

    ctx.open_tty = reached  # type: ignore[method-assign]
    with pytest.raises(_Reached):
        run([], ctx)


def test_setup_guide_does_not_start_when_the_process_table_cannot_be_read(paths):
    def broken() -> dict:
        raise ProcessTableError("ps exited 1")

    ctx = make_ctx(paths, interactive=True, client=FakeClient(down=True), process_table=broken)
    ctx.open_tty = _no_local_step  # type: ignore[method-assign]
    assert run([], ctx) == EXIT_UNAVAILABLE  # fails closed, like the manager's check
    assert "설정 안내를 열지 않았습니다" in err_of(ctx)


def test_orch_cred_add_in_the_panel_stores_no_token(paths):
    ctx = make_ctx(
        paths,
        interactive=True,
        process_table=lambda: terminal_table(*CLAUDE_APP_PANEL),
        run_attached=_no_local_step,
    )
    assert run(["cred", "add", "claude-setup-token"], ctx) == EXIT_FAILED
    assert "토큰을 넣지 않았습니다" in err_of(ctx) and "앱(Claude)" in err_of(ctx)


@pytest.mark.parametrize("keys", [[b"m"], [b"o", b"2"]])
def test_home_with_no_manager_runs_no_local_step_in_the_panel(paths, keys):
    """M2: with no manager to refuse, the home screen's token and manager-start steps
    check the terminal themselves."""
    ctx = make_ctx(paths, process_table=lambda: terminal_table(*CLAUDE_APP_PANEL))
    clock = Clock(T0)
    term = FakeTerm([*keys, b"q"], clock=clock)
    backend = Backend(paths, lambda t: HumanClient(paths.human_socket, tty=term, timeout=t), clock=clock)
    screen = HomeScreen(
        term,
        backend,
        clock=clock,
        color=False,
        run_attached=_no_local_step,
        start_manager=_no_local_step,
        local_refusal=lambda: local_refusal(ctx),
    )
    screen.run()
    assert not screen.live and screen.outcome == "failed"
    assert "앱(Claude)" in screen.message
    assert ENTER_PROMPT_KO not in term.text()


def paste_bytes(text: str) -> bytes:
    return b"\x1b[200~" + text.encode() + b"\x1b[201~"


def _home(paths, script):
    clock = Clock(T0)
    term = FakeTerm(script, clock=clock)
    backend = Backend(
        paths, lambda t: HumanClient(paths.human_socket, tty=term, timeout=t), clock=clock, own_agent=no_agent
    )
    screen = HomeScreen(term, backend, clock=clock, color=False, start_manager=lambda pp: 99)
    screen.run()
    return screen, term


def test_home_in_panel_shows_limit_and_refuses_other_keys(paths):
    with serving(paths, STOP_ONLY_PEER) as s:
        screen, term = _home(paths, [b"e", b"q"])
    text = term.text()
    assert "앱(Claude)" in text and "m 관리 프로그램 띄우기" not in text
    assert screen.live and "앱(Claude)" in screen.message  # the refused key says why at once
    assert screen.allowed_ops == p.STOP_ONLY_OPS
    assert "이벤트가 없습니다" not in text  # no empty events page after a refusal
    assert [r.op for r, _ in s.calls if r.op is not Op.TOP] == []
    assert s.refusals == []  # the screen sent nothing the socket would refuse


def _panel_board() -> TopView:
    return TopView(
        now=T0,
        merged=1,
        running=0,
        judging=0,
        merge_queue=0,
        paused=True,
        decisions=(DecisionView("lineage_held", "L1", "3연속 실패"),),
        goals_needing_cards=("G1",),
        unapplied_control=True,
    )


@pytest.mark.parametrize(
    "keys",
    [
        [b"1"],  # '지금 할 일' 1: resume the pause (identity)
        [b"2"],  # 2: unhold L1
        [b"3"],  # 3: card file for G1 (would ask for a path first)
        [b"4"],  # 4: control files to apply (would show a diff first)
        [b"p"],  # pause or resume
        [b"g", b"1"],  # new goal (would ask for a folder and a text first)
        [b"o", b"1"],  # offering on or off
        [b"o", b"2"],  # Claude token
        [b"o", b"3"],  # apply control files
        [paste_bytes("L1 보류 풀어"), b"\r"],  # the input box
    ],
)
def test_home_in_panel_asks_nothing_before_an_op_it_would_refuse(paths, keys):
    """Owner decision 2: no details page, no Enter, no path prompt for an op the socket
    refuses from this terminal; the reason shows right away and nothing is sent."""
    with serving(paths, STOP_ONLY_PEER, view=_panel_board()) as s:
        screen, term = _home(paths, [*keys, b"q"])
    assert "앱(Claude)" in screen.message and screen.outcome == "failed"
    assert "read_burst" not in term.events and "readline" not in term.events  # no confirm
    assert ENTER_PROMPT_KO not in term.text()
    assert [r.op for r, _ in s.calls if r.op is not Op.TOP] == []
    assert s.refusals == []


def test_home_in_panel_stop_still_works(paths):
    with serving(paths, STOP_ONLY_PEER, view=_panel_board()) as s:
        screen, term = _home(paths, [b"s", b"1", b"\r", b"q"])
    assert [r.op for r, _ in s.calls if r.op is not Op.TOP] == [Op.STOP]
    assert ENTER_PROMPT_KO in term.text() and screen.outcome == "ok"
    assert s.refusals == [] and not os.path.lexists(paths.stop_request)


def test_home_in_panel_shows_an_item_with_nothing_to_choose(paths):
    view = TopView(
        now=T0, merged=0, running=0, judging=0, merge_queue=0,
        agy_login_needed=True, agy_login_reason="not logged in",
    )  # fmt: skip
    with serving(paths, STOP_ONLY_PEER, view=view) as s:
        screen, term = _home(paths, [b"1", b"x", b"q"])
    text = term.text()
    assert "== 지금 할 일 1 ==" in text and "Google 계정으로 로그인합니다" in text
    assert screen.outcome is None and "이 항목에는 아직" not in text
    assert [r.op for r, _ in s.calls if r.op is not Op.TOP] == [] and s.refusals == []


@pytest.mark.parametrize(
    ("peer_check", "allowed", "needle"),
    [
        (STOP_ONLY_PEER, p.STOP_ONLY_OPS, "앱(Claude)"),
        (DENY_PEER, frozenset(), "AI 에이전트(claude)"),
        (peer(PeerLevel.OPERATE), None, None),
    ],
)
def test_backend_view_names_what_the_terminal_may_call(paths, peer_check, allowed, needle):
    _db(paths)
    with serving(paths, peer_check):
        b = Backend(
            paths, lambda t: HumanClient(paths.human_socket, timeout=t), clock=Clock(T0), own_agent=no_agent
        )
        state = b.view()
    assert state.live and state.allowed_ops == allowed
    if needle is None:
        assert state.limit_ko is None and state.note_ko is None
    else:
        assert needle in (state.limit_ko or "") and needle in (state.note_ko or "")


def test_home_in_deny_terminal_refuses_stop_without_asking(paths):
    _db(paths)
    with serving(paths, DENY_PEER) as s:
        screen, term = _home(paths, [b"s", b"q"])
    assert "AI 에이전트(claude)" in screen.message and screen.outcome == "failed"
    assert screen.allowed_ops == frozenset()
    assert ENTER_PROMPT_KO not in term.text() and "== 멈추기 ==" not in term.text()
    assert s.calls == [] and not os.path.lexists(paths.stop_request)


def test_home_in_deny_terminal_shows_reason_not_generic_note(paths):
    _db(paths)
    with serving(paths, DENY_PEER):
        screen, term = _home(paths, [b"q"])
    text = term.text()
    assert "AI 에이전트(claude)" in text and "응답을 읽지 못했습니다" not in text
    assert "m 관리 프로그램 띄우기" not in text  # the manager is up; it refused
    assert screen.live and screen.view is not None
