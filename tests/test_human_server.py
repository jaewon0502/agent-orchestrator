"""orch.human.server and orch.human.client over real Unix sockets.

Sockets live in a short temp dir under /tmp (macOS socket paths are limited to
104 bytes). Peer checks and terminal writers are injected; terminal tests use a
pseudo-terminal the test opens itself, never the person's terminal.
"""

from __future__ import annotations

import contextlib
import json
import os
import re
import select
import shutil
import socket
import stat
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

import pytest

from orch.human import client as cl
from orch.human import protocol as p
from orch.human.client import HumanClient, HumanError, ManagerUnavailable, confirm_enter
from orch.human.identity import IdentityGate
from orch.human.protocol import ErrorCode, Op
from orch.human.server import HumanServer, PeerContext, make_peer_check
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict

TTY = "/dev/ttys901"
CODE_RE = re.compile(r"확인 코드: ([A-Z0-9]{6})")
PEER_PID = 4242


@pytest.fixture
def sockdir():
    d = tempfile.mkdtemp(dir="/tmp", prefix="oh")
    yield Path(d)
    shutil.rmtree(d, ignore_errors=True)


def peer(level: PeerLevel = PeerLevel.OPERATE, *reasons: str):
    def check(conn):
        return PeerIdentity(pid=PEER_PID, uid=os.getuid()), PeerVerdict(level, tuple(reasons))

    return check


class Clock:
    def __init__(self) -> None:
        self.t = 1_000_000.0

    def __call__(self) -> float:
        return self.t


class Writer:
    def __init__(self) -> None:
        self.writes: list[tuple[str, str]] = []

    def __call__(self, path: str, text: str) -> None:
        self.writes.append((path, text))

    def code(self) -> str:
        m = CODE_RE.search(self.writes[-1][1])
        assert m
        return m.group(1)


class Handler:
    """Records calls; per-op answers can be set."""

    def __init__(self) -> None:
        self.calls: list[tuple[p.Request, PeerContext]] = []
        self.answers: dict[str, object] = {}

    def __call__(self, req: p.Request, ctx: PeerContext) -> p.Response:
        self.calls.append((req, ctx))
        ans = self.answers.get(req.op.value)
        if callable(ans):
            return ans(req, ctx)
        if isinstance(ans, p.Response):
            return ans
        return p.ok(req.id, {"op": req.op.value})


@contextlib.contextmanager
def running(sockdir: Path, *, level=PeerLevel.OPERATE, tty=TTY, identity=True, **kw):
    handler, writer = Handler(), Writer()
    gate = IdentityGate(Clock(), writer) if identity else None
    srv = HumanServer(
        sockdir / "human" / "orch.sock",
        handler,
        peer_check=kw.pop("peer_check", None) or peer(level),
        identity=gate,
        tty_of_pid=lambda pid: tty,
        **kw,
    )
    srv.start()
    try:
        yield SimpleNamespace(srv=srv, handler=handler, writer=writer, gate=gate, path=srv.path)
    finally:
        srv.close()


def raw_call(path: Path, obj_or_bytes, timeout: float = 5.0) -> dict:
    data = obj_or_bytes if isinstance(obj_or_bytes, bytes) else json.dumps(obj_or_bytes).encode() + b"\n"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(path))
        try:
            s.sendall(data)
        except (BrokenPipeError, ConnectionResetError):
            pass  # a busy server may answer and close before reading; its reply is still queued
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
    return json.loads(buf)


def rq(op, args=None, rid="r1", **extra):
    obj = {"v": 1, "id": rid, "op": op, "args": args or {}}
    obj.update(extra)
    return obj


# --------------------------------------------------------------------------- socket file


def test_socket_and_dir_modes(sockdir):
    with running(sockdir) as s:
        st = os.lstat(s.path)
        assert stat.S_ISSOCK(st.st_mode) and stat.S_IMODE(st.st_mode) == 0o600
        assert st.st_uid == os.getuid()
        dst = os.lstat(s.path.parent)
        assert stat.S_IMODE(dst.st_mode) == 0o700 and dst.st_uid == os.getuid()
    assert not s.path.exists()


def test_refuses_loose_socket_dir(sockdir):
    d = sockdir / "human"
    d.mkdir(mode=0o755)
    os.chmod(d, 0o755)
    srv = HumanServer(d / "orch.sock", Handler(), peer_check=peer())
    with pytest.raises(PermissionError):
        srv.start()


def test_removes_stale_socket(sockdir):
    d = sockdir / "human"
    d.mkdir(mode=0o700)
    path = d / "orch.sock"
    stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stale.bind(str(path))
    stale.close()  # file left behind, nobody listening
    assert stat.S_ISSOCK(os.lstat(path).st_mode)
    with running(sockdir) as s:
        assert raw_call(s.path, rq("status"))["ok"] is True


def test_refuses_to_remove_non_socket(sockdir):
    d = sockdir / "human"
    d.mkdir(mode=0o700)
    path = d / "orch.sock"
    path.write_text("keep me")
    srv = HumanServer(path, Handler(), peer_check=peer())
    with pytest.raises(PermissionError):
        srv.start()
    assert path.read_text() == "keep me"


def test_refuses_live_socket(sockdir):
    with running(sockdir) as s:
        other = HumanServer(s.path, Handler(), peer_check=peer())
        with pytest.raises(RuntimeError):
            other.start()
        assert raw_call(s.path, rq("status"))["ok"] is True


def test_path_too_long(sockdir):
    with pytest.raises(ValueError):
        HumanServer(sockdir / ("x" * 120) / "orch.sock", Handler(), peer_check=peer())


def test_close_unlinks_only_own_socket(sockdir):
    with running(sockdir) as s:
        os.unlink(s.path)
        s.path.write_text("someone else's file")
    assert s.path.read_text() == "someone else's file"


# --------------------------------------------------------------------------- peer levels


def test_operate_peer_any_op(sockdir):
    with running(sockdir) as s:
        r = raw_call(s.path, rq("pause"))
        assert r == {"v": 1, "id": "r1", "ok": True, "result": {"op": "pause"}}
        req, ctx = s.handler.calls[0]
        assert req.op is Op.PAUSE and ctx.level is PeerLevel.OPERATE and ctx.pid == PEER_PID
        assert ctx.identity_verified is False


def test_readonly_peer_status_only(sockdir):
    with running(sockdir, level=PeerLevel.READONLY) as s:
        assert raw_call(s.path, rq("status"))["ok"] is True
        for op, args in (("top", {}), ("stop", {}), ("pause", {}), ("unhold", {"target": "L1"})):
            r = raw_call(s.path, rq(op, args))
            assert r["ok"] is False and r["error"]["code"] == "readonly"
        assert [c[0].op for c in s.handler.calls] == [Op.STATUS]
        assert s.writer.writes == []


def test_denied_peer(sockdir):
    with running(sockdir, level=PeerLevel.DENY) as s:
        r = raw_call(s.path, rq("status"))
        assert r["ok"] is False and r["error"]["code"] == "denied"
        assert s.handler.calls == []


def test_failing_peer_check_denies(sockdir):
    def boom(conn):
        raise RuntimeError("ps exploded")

    with running(sockdir, peer_check=boom) as s:
        r = raw_call(s.path, rq("status"))
        assert r["error"]["code"] == "denied"
        assert s.handler.calls == []


def test_default_peer_check_denies_the_manager_itself(sockdir):
    # The test process is both ends here; check_human_peer denies the manager's own pid.
    with running(sockdir, peer_check=make_peer_check()) as s:
        r = raw_call(s.path, rq("status"))
        assert r["error"]["code"] == "denied"


def test_default_peer_check_fails_closed_without_process_table(sockdir):
    def no_ps():
        raise RuntimeError("no ps")

    with running(sockdir, peer_check=make_peer_check(manager_pid=1, table=no_ps)) as s:
        assert raw_call(s.path, rq("status"))["error"]["code"] == "denied"


# --------------------------------------------------------------------------- requests


def test_bad_request_keeps_connection(sockdir):
    with running(sockdir) as s, socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
        c.settimeout(5)
        c.connect(str(s.path))
        f = c.makefile("rwb")
        f.write(b"garbage\n")
        f.flush()
        first = json.loads(f.readline())
        assert first["ok"] is False and first["error"]["code"] == "bad_request" and first["id"] == "-"
        f.write(json.dumps(rq("status", rid="r2")).encode() + b"\n")
        f.flush()
        second = json.loads(f.readline())
        assert second["ok"] is True and second["id"] == "r2"


def test_too_large_closes(sockdir):
    with running(sockdir) as s, socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
        # A line over the cap ends the connection. Exactly the cap with no newline is
        # already over it, and the server reads every byte before it answers and closes,
        # so the write cannot race the close (macOS fails a write after it: ENOTCONN).
        head = b'{"v":1,"id":"a","op":"goal_add","args":{"repo":"R1","prompt":"'
        data = head + b"x" * (p.MAX_MESSAGE_BYTES - len(head))
        assert len(data) == p.MAX_MESSAGE_BYTES
        c.settimeout(5)
        c.connect(str(s.path))
        c.sendall(data)
        r = json.loads(c.makefile("rb").readline())
        assert r["error"]["code"] == "too_large"
        assert s.handler.calls == []


def test_secret_in_goal_refused_without_echo(sockdir):
    token = "sk-ant-oat01-" + "Zq9x" * 10
    with running(sockdir) as s:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
            c.settimeout(5)
            c.connect(str(s.path))
            c.sendall(json.dumps(rq("goal_add", {"repo": "R1", "prompt": f"키 {token}"})).encode() + b"\n")
            raw = c.recv(65536)
        assert b"secret_detected" in raw
        assert token[:16].encode() not in raw
        assert s.handler.calls == []


def test_handler_exception_is_internal_without_detail(sockdir):
    def explode(req, ctx):
        raise RuntimeError("/secret/path/leak")

    with running(sockdir) as s:
        s.handler.answers["status"] = explode
        r = raw_call(s.path, rq("status"))
        assert r["error"]["code"] == "internal"
        assert "/secret/path" not in json.dumps(r)


def test_handler_cannot_issue_challenges(sockdir):
    with running(sockdir) as s:
        s.handler.answers["status"] = p.challenge_response("x", p.Challenge("abcdefgh", 1.0, "가짜"))
        assert raw_call(s.path, rq("status"))["error"]["code"] == "internal"


def test_response_id_is_request_id(sockdir):
    with running(sockdir) as s:
        s.handler.answers["status"] = p.ok("other-id", {"a": 1})
        r = raw_call(s.path, rq("status", rid="mine"))
        assert r["id"] == "mine" and r["result"] == {"a": 1}


def test_busy_when_full(sockdir):
    with running(sockdir, max_connections=1) as s, socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as first:
        first.settimeout(5)
        first.connect(str(s.path))
        first.sendall(json.dumps(rq("status")).encode() + b"\n")
        assert json.loads(first.makefile("rb").readline())["ok"] is True  # slot now held
        r = raw_call(s.path, rq("status"))
        assert r["error"]["code"] == "busy"


def test_close_ends_open_connections(sockdir):
    with running(sockdir, read_timeout=30) as s:
        c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        c.settimeout(5)
        c.connect(str(s.path))
        c.sendall(json.dumps(rq("status")).encode() + b"\n")
        c.makefile("rb").readline()
    try:
        assert c.recv(10) == b""  # server side closed
    finally:
        c.close()
    assert not s.srv.running


# --------------------------------------------------------------------------- identity flow


def test_identity_op_needs_challenge_then_confirm(sockdir):
    with running(sockdir) as s:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as c:
            c.settimeout(5)
            c.connect(str(s.path))
            c.sendall(json.dumps(rq("unhold", {"target": "L42"})).encode() + b"\n")
            raw = c.makefile("rb").readline()
        first = json.loads(raw)
        assert first["ok"] is False and set(first) == {"v", "id", "ok", "challenge"}
        assert first["challenge"]["hint_ko"] == "보류 해제 L42"
        assert s.handler.calls == []  # nothing ran yet
        [(path, _)] = s.writer.writes
        assert path == TTY
        code = s.writer.code()
        assert code.encode() not in raw  # the code never crosses the socket

        cid = first["challenge"]["challenge_id"]
        wrong = "AAAAAA" if code != "AAAAAA" else "CCCCCC"
        r = raw_call(s.path, rq("unhold", {"target": "L42"}, confirm={"challenge_id": cid, "code": wrong}))
        assert r["error"]["code"] == "code_wrong"
        assert s.handler.calls == []

        r = raw_call(s.path, rq("unhold", {"target": "L42"}, confirm={"challenge_id": cid, "code": code}))
        assert r["ok"] is True
        [(req, ctx)] = s.handler.calls
        assert req.op is Op.UNHOLD and ctx.identity_verified is True and ctx.tty_path == TTY

        again = raw_call(s.path, rq("unhold", {"target": "L42"}, confirm={"challenge_id": cid, "code": code}))
        assert again["error"]["code"] == "challenge_unknown"
        assert len(s.handler.calls) == 1


def test_confirm_for_other_target_fails(sockdir):
    with running(sockdir) as s:
        first = raw_call(s.path, rq("unhold", {"target": "L42"}))
        cid, code = first["challenge"]["challenge_id"], s.writer.code()
        r = raw_call(s.path, rq("unhold", {"target": "L43"}, confirm={"challenge_id": cid, "code": code}))
        assert r["error"]["code"] == "challenge_mismatch"
        assert s.handler.calls == []


def test_policy_apply_needs_identity(sockdir):
    with running(sockdir) as s:
        r = raw_call(s.path, rq("policy_apply", {"plan_hash": "b" * 64}))
        assert "challenge" in r and s.handler.calls == []


def test_no_terminal_no_identity(sockdir):
    with running(sockdir, tty=None) as s:
        r = raw_call(s.path, rq("unhold", {"target": "L42"}))
        assert r["error"]["code"] == "no_tty"
        assert s.writer.writes == [] and s.handler.calls == []


def test_no_gate_no_identity(sockdir):
    with running(sockdir, identity=False) as s:
        r = raw_call(s.path, rq("unhold", {"target": "L42"}))
        assert r["error"]["code"] == "identity_unavailable"
        assert s.handler.calls == []


def test_conditional_resume_after_pause_only_needs_no_identity(sockdir):
    with running(sockdir) as s:
        r = raw_call(s.path, rq("resume"))
        assert r["ok"] is True
        assert s.writer.writes == []
        assert s.handler.calls[0][1].identity_verified is False


def test_conditional_resume_lifting_stop_needs_identity(sockdir):
    def resume(req, ctx):
        if not ctx.identity_verified:
            return p.fail(req.id, ErrorCode.IDENTITY_REQUIRED, "본인 확인이 필요합니다")
        return p.ok(req.id, {"resumed": True})

    with running(sockdir) as s:
        s.handler.answers["resume"] = resume
        first = raw_call(s.path, rq("resume", {"scope": "all"}))
        assert "challenge" in first
        assert first["challenge"]["hint_ko"] == "전체 정지·일시정지 풀고 재개"
        cid, code = first["challenge"]["challenge_id"], s.writer.code()
        r = raw_call(s.path, rq("resume", {"scope": "all"}, confirm={"challenge_id": cid, "code": code}))
        assert r == {"v": 1, "id": "r1", "ok": True, "result": {"resumed": True}}
        assert [c[1].identity_verified for c in s.handler.calls] == [False, True]


def test_readonly_peer_cannot_confirm(sockdir):
    with running(sockdir, level=PeerLevel.READONLY) as s:
        r = raw_call(
            s.path, rq("unhold", {"target": "L42"}, confirm={"challenge_id": "abcdefgh", "code": "AAAAAA"})
        )
        assert r["error"]["code"] == "readonly"


# --------------------------------------------------------------------------- client


class FakeTty:
    def __init__(self, *, line=None, bursts=()):
        self.events: list[tuple[str, object]] = []
        self.line = line  # callable or str
        self.bursts = list(bursts)
        self.in_keypress = False

    def flush_input(self):
        self.events.append(("flush", self.in_keypress))

    def write(self, text):
        self.events.append(("write", text))

    def readline(self):
        self.events.append(("readline", None))
        return self.line() if callable(self.line) else self.line

    @contextlib.contextmanager
    def keypress_mode(self):
        self.in_keypress = True
        self.events.append(("keypress_on", None))
        try:
            yield
        finally:
            self.in_keypress = False
            self.events.append(("keypress_off", None))

    def read_burst(self):
        self.events.append(("read_burst", None))
        return self.bursts.pop(0)

    def written(self) -> str:
        return "".join(t for k, t in self.events if k == "write")


def test_client_plain_call(sockdir):
    with running(sockdir) as s:
        assert HumanClient(s.path).call("pause") == {"op": "pause"}


def test_client_error_is_human_error(sockdir):
    with running(sockdir) as s:
        s.handler.answers["goal_show"] = lambda req, ctx: p.fail(
            req.id, ErrorCode.NOT_FOUND, "그런 목표가 없습니다"
        )
        with pytest.raises(HumanError) as ei:
            HumanClient(s.path).call("goal_show", {"goal_id": "G9"})
        assert ei.value.code == "not_found" and ei.value.message_ko == "그런 목표가 없습니다"


def test_client_validates_before_sending(sockdir):
    with running(sockdir) as s:
        with pytest.raises(HumanError) as ei:
            HumanClient(s.path).call("unhold", {"target": "X1"})
        assert ei.value.code == "bad_request"
        assert s.handler.calls == []


def test_client_identity_flow_flushes_then_prompts(sockdir):
    with running(sockdir) as s:
        tty = FakeTty(line=lambda: s.writer.code())
        assert HumanClient(s.path, tty=tty).call("unhold", {"target": "L42"}) == {"op": "unhold"}
        kinds = [k for k, _ in tty.events]
        assert kinds[:3] == ["flush", "write", "readline"]
        assert tty.events[1][1] == cl.CODE_PROMPT_KO
        assert s.handler.calls[0][1].identity_verified is True


@pytest.mark.parametrize(
    "answers, code",
    [
        (["zzzzzz", "AAAAAA", "CCCCCC"], "code_locked"),  # three wrong codes lock the challenge
        (["", "zzzzzz", ""], "code_wrong"),  # empty entries use a prompt but not a server try
    ],
)
def test_client_gives_up_after_three_prompts(sockdir, answers, code):
    with running(sockdir) as s:
        it = iter(answers)

        def typed():
            nxt = next(it)
            return nxt if nxt != s.writer.code() else "MMMMMM"

        tty = FakeTty(line=typed)
        with pytest.raises(HumanError) as ei:
            HumanClient(s.path, tty=tty).call("unhold", {"target": "L42"})
        assert ei.value.code == code
        assert [k for k, _ in tty.events].count("readline") == 3
        assert s.handler.calls == []


def test_client_wrong_then_right(sockdir):
    with running(sockdir) as s:
        seq = []

        def typed():
            seq.append(1)
            code = s.writer.code()
            return ("AAAAAA" if code != "AAAAAA" else "CCCCCC") if len(seq) == 1 else code

        tty = FakeTty(line=typed)
        assert HumanClient(s.path, tty=tty).call("unhold", {"target": "L42"}) == {"op": "unhold"}
        assert "확인 코드가 맞지 않습니다" in tty.written()


def test_client_manager_absent(sockdir):
    with pytest.raises(ManagerUnavailable) as ei:
        HumanClient(sockdir / "nope.sock", timeout=1).call("stop")
    assert "관리 프로그램이 답하지 않습니다" in ei.value.message_ko


def test_client_manager_not_answering(sockdir):
    release = threading.Event()

    def slow(req, ctx):
        release.wait(10)
        return p.ok(req.id)

    with running(sockdir) as s:
        s.handler.answers["stop"] = slow
        try:
            with pytest.raises(ManagerUnavailable):
                HumanClient(s.path, timeout=0.3).call("stop")
        finally:
            release.set()


# --------------------------------------------------------------------------- confirm_enter


@pytest.mark.parametrize(
    "burst, want",
    [
        (b"\n", True),
        (b"\r", True),
        (b"y", False),
        (b"\n\n", False),
        (b"rm -rf\n", False),
        (b"\x1b[200~\n\x1b[201~", False),
        (b"\r\n", False),
    ],
)
def test_confirm_enter_only_single_enter(burst, want):
    tty = FakeTty(bursts=[burst])
    assert confirm_enter(tty, "전체 정지: 시도 3개, 원격 작업 1개를 끝냅니다") is want


def test_confirm_enter_order_and_cleaning():
    tty = FakeTty(bursts=[b"\n"])
    confirm_enter(tty, "보류 해제 L42\n이유: \x1b]52;c;ZXZpbA==\x07나쁜‮글")
    kinds = [k for k, _ in tty.events]
    # key-press mode first, then drop typed-ahead input, then show, then read.
    assert kinds.index("keypress_on") < kinds.index("flush") < kinds.index("read_burst")
    flush_at = kinds.index("flush")
    assert dict(tty.events)["flush"] is True  # flushed inside key-press mode
    shown = "".join(t for k, t in tty.events[flush_at:] if k == "write")
    assert "보류 해제 L42" in shown and cl.ENTER_PROMPT_KO in shown
    assert "]52" not in tty.written() and "‮" not in tty.written()
    assert "\x1b[?2004h" in tty.written() and "\x1b[?2004l" in tty.written()


@pytest.fixture
def pty():
    master, slave = os.openpty()
    path = os.ttyname(slave)
    yield SimpleNamespace(master=master, slave=slave, path=path)
    os.close(master)
    os.close(slave)


def _type_after_prompt(master: int, data: bytes, marker: bytes) -> threading.Thread:
    def run():
        seen = b""
        while marker not in seen:
            if not select.select([master], [], [], 5)[0]:
                return
            seen += os.read(master, 4096)
        os.write(master, data)

    t = threading.Thread(target=run, daemon=True)
    t.start()
    return t


def test_confirm_enter_on_pty_drops_typed_ahead(pty):
    os.write(pty.master, b"\n")  # pressed before the screen: must not count
    with cl.DevTty(pty.path) as tty:
        t = _type_after_prompt(pty.master, b"\r", cl.ENTER_PROMPT_KO.encode())
        assert confirm_enter(tty, "전체 정지") is True
        t.join(5)


def test_confirm_enter_on_pty_refuses_paste(pty):
    with cl.DevTty(pty.path) as tty:
        t = _type_after_prompt(pty.master, b"orch stop\n", cl.ENTER_PROMPT_KO.encode())
        assert confirm_enter(tty, "전체 정지") is False
        t.join(5)


def test_devtty_flush_and_readline_on_pty(pty):
    os.write(pty.master, b"OLDCODE\n")
    with cl.DevTty(pty.path) as tty:
        tty.flush_input()
        t = _type_after_prompt(pty.master, b"ACDE34\n", cl.CODE_PROMPT_KO.encode())
        tty.write(cl.CODE_PROMPT_KO)
        assert tty.readline() == "ACDE34"
        t.join(5)
