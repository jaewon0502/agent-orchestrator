"""The `orch` home screen state machine (DESIGN §18, §18.1) driven by scripted keys.

A FakeTerm supplies key bursts and lines; a FakeClient (or a real HumanServer with
an IdentityGate on a short /tmp socket) answers the ops. No real terminal.
"""

from __future__ import annotations

import contextlib
import os
import re
from collections.abc import Iterator

import pytest

from cli_fakes import FAKE_TOKEN, TICK, Clock, FakeClient, FakeTerm, Line, no_agent, short_paths
from orch.cli.backend import Backend
from orch.cli.home import HomeScreen
from orch.human import protocol as p
from orch.human.client import HumanClient, HumanError, ManagerUnavailable
from orch.human.identity import IdentityGate
from orch.human.protocol import Op, validate_args
from orch.human.render import AttemptView, CliRefusedView, DecisionView, PlaceView, TopView
from orch.human.server import HumanServer
from orch.human.wordtable import SECRET_HINT_KO
from orch.model import AttemptRecord, Card, CardKind, CardSpec, CardState, Goal, GoalState, Repo, RoleName
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict
from orch.store import repo
from orch.store.db import migrate, open_db

T0 = 2_000_000.0
OFF = "claude.claude_plan.default.high"
ENTER = b"\r"
ESC = b"\x1b"
CODE_RE = re.compile(r"확인 코드: ([A-Z0-9]{6})")


def paste(text: str) -> bytes:
    return b"\x1b[200~" + text.encode() + b"\x1b[201~"


def make_view(**kw) -> TopView:
    base = dict(
        now=T0,
        merged=0,
        running=2,
        judging=0,
        merge_queue=0,
        places=(PlaceView("mac", "mac"), PlaceView("vm1", "docker_remote")),
        attempts=(
            AttemptView("A7", "C00002", "running", "build", OFF, "mac", T0 - 60),
            AttemptView("A8", "C00003", "running", "build", OFF, "vm1", T0 - 30),
        ),
        decisions=(DecisionView("lineage_held", "L1", "3연속 실패"),),
    )
    base.update(kw)
    return TopView(**base)


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


class World:
    """A FakeClient whose board follows pause/resume, plus a screen factory."""

    def __init__(self, paths, view: TopView | None = None, **answers) -> None:
        self.paths = paths
        self.clock = Clock(T0)
        self.view = view or make_view()
        self.client = FakeClient(
            {
                "top": lambda a: {"view": self.view.to_dict()},
                "pause": self._pause,
                "resume": self._resume,
                **answers,
            }
        )
        self.backend = Backend(paths, self.client.factory(), clock=self.clock, own_agent=no_agent)

    def _pause(self, args):
        self.view = TopView.from_dict({**self.view.to_dict(), "paused": True})
        return {"paused": True}

    def _resume(self, args):
        self.view = TopView.from_dict({**self.view.to_dict(), "paused": False})
        return {"scope": args["scope"]}

    def screen(self, script, **kw) -> tuple[HomeScreen, FakeTerm]:
        term = FakeTerm(script, clock=self.clock)
        kw.setdefault("color", False)
        kw.setdefault("cwd", lambda: str(self.paths.state_root))
        return HomeScreen(term, self.backend, clock=self.clock, **kw), term

    def actions(self) -> list[tuple[str, dict]]:
        return self.client.without("top", "status")


def run_screen(screen: HomeScreen, term: FakeTerm) -> None:
    screen.run()
    assert term.script == [], f"unused script: {term.script!r}"


# --------------------------------------------------------------------------- s: stop


def test_stop_confirm_calls_stop_all(paths):
    w = World(paths)
    screen, term = w.screen([b"s", b"1", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("stop", validate_args(Op.STOP, {"scope": "all"}))]
    out = term.text()
    assert "실행 중 시도 2개(원격 작업 1개)" in out  # from the board, not from typed text
    assert "전체 정지했습니다" in screen.message
    stop_idx = w.client.ops().index("stop")
    assert w.client.timeouts[stop_idx] == 3.0


def test_stop_other_key_cancels(paths):
    w = World(paths)
    screen, term = w.screen([b"s", b"1", b"y", b"q"])
    run_screen(screen, term)
    assert w.actions() == []
    assert screen.outcome == "cancelled"


def test_stop_pasted_enter_does_not_confirm(paths):
    w = World(paths)
    screen, term = w.screen([b"s", b"1", paste("\r"), b"s", b"1", b"\r\r", b"q"])
    run_screen(screen, term)
    assert w.actions() == []


def test_stop_card_picks_from_board_and_confirms(paths):
    w = World(paths)
    screen, term = w.screen([b"s", b"2", b"2", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("stop", validate_args(Op.STOP, {"scope": "card", "target": "C00003"}))]
    assert "이 카드의 실행 중 시도: A8" in term.text()


def test_stop_vendor(paths):
    w = World(paths)
    screen, term = w.screen([b"s", b"4", b"2", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("stop", validate_args(Op.STOP, {"scope": "vendor", "target": "google"}))]


def test_stop_without_manager_leaves_request_file(paths):
    w = World(paths)
    w.client.down = True
    screen, term = w.screen([b"s", b"1", ENTER, b"q"])
    run_screen(screen, term)
    assert os.path.lexists(paths.stop_request)
    assert screen.outcome == "unavailable"
    assert "정지 요청 파일" in screen.message


# --------------------------------------------------------------------------- p: pause toggle


def test_pause_toggle(paths):
    w = World(paths)
    screen, term = w.screen([b"p", ENTER, b"p", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [
        ("pause", validate_args(Op.PAUSE, {})),
        ("resume", validate_args(Op.RESUME, {"scope": "all"})),
    ]
    # resume may need the identity code: it runs with the terminal in cooked mode
    assert term.events.count("cooked_on") == 1 and term.events.count("cooked_off") == 1


def test_pause_cancelled(paths):
    w = World(paths)
    screen, term = w.screen([b"p", b"n", b"q"])
    run_screen(screen, term)
    assert w.actions() == []


# --------------------------------------------------------------------------- todo -> unhold, identity


def _peer(conn):
    return PeerIdentity(pid=4242, uid=os.getuid()), PeerVerdict(PeerLevel.OPERATE, ())


class _Writer:
    def __init__(self) -> None:
        self.writes: list[tuple[str, str]] = []

    def __call__(self, path: str, text: str) -> None:
        self.writes.append((path, text))

    def code(self) -> str:
        m = CODE_RE.search(self.writes[-1][1])
        assert m
        return m.group(1)


@contextlib.contextmanager
def live_manager(paths, view: TopView) -> Iterator[tuple[list, _Writer]]:
    calls: list[tuple[p.Request, object]] = []
    writer = _Writer()

    def handler(req, ctx):
        calls.append((req, ctx))
        if req.op is Op.TOP:
            return p.ok(req.id, {"view": view.to_dict()})
        if req.op is Op.UNHOLD:
            return p.ok(req.id, {"target": req.args["target"], "cards": ["C00001"]})
        return p.ok(req.id, {})

    srv = HumanServer(
        paths.human_socket,
        handler,
        peer_check=_peer,
        identity=IdentityGate(Clock(T0), writer),
        tty_of_pid=lambda pid: "/dev/ttys901",
    )
    srv.start()
    try:
        yield calls, writer
    finally:
        srv.close()


def test_todo_unhold_with_identity_code(paths):
    view = make_view()
    with live_manager(paths, view) as (calls, writer):
        clock = Clock(T0)
        script = [b"1", b"1", ENTER, Line(writer.code), b"q"]
        term = FakeTerm(script, clock=clock)
        backend = Backend(
            paths,
            lambda t: HumanClient(paths.human_socket, tty=term, timeout=t),
            clock=clock,
            own_agent=no_agent,
        )
        screen = HomeScreen(term, backend, clock=clock, color=False)
        run_screen(screen, term)
    ops = [req.op for req, _ in calls]
    assert ops.count(Op.UNHOLD) == 1  # the challenge round never reached the handler
    [(req, ctx)] = [(r, c) for r, c in calls if r.op is Op.UNHOLD]
    assert req.args == validate_args(Op.UNHOLD, {"target": "L1"})
    assert ctx.identity_verified
    # code prompt on the normal screen: cooked on, then the prompt was read, then cooked off
    i = term.events.index("cooked_on")
    assert term.events[i:].index("readline") < term.events[i:].index("cooked_off")
    assert "보류를 풀었습니다" in screen.message


def test_todo_unhold_wrong_code_is_refused(paths):
    view = make_view()
    with live_manager(paths, view) as (calls, writer):
        clock = Clock(T0)
        bad = [Line("ZZZZZZ")] * 3
        term = FakeTerm([b"1", b"1", ENTER, *bad, b"q"], clock=clock)
        backend = Backend(
            paths,
            lambda t: HumanClient(paths.human_socket, tty=term, timeout=t),
            clock=clock,
            own_agent=no_agent,
        )
        screen = HomeScreen(term, backend, clock=clock, color=False)
        while term.script and not screen.done:
            screen.step()
    assert not [r for r, _ in calls if r.op is Op.UNHOLD]
    assert screen.outcome == "failed"


def test_todo_unhold_with_note(paths):
    w = World(paths)
    screen, term = w.screen([b"1", b"2", paste("로그 확인함"), ENTER, ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("unhold", validate_args(Op.UNHOLD, {"target": "L1", "note": "로그 확인함"}))]


def test_todo_number_out_of_range(paths):
    w = World(paths)
    screen, term = w.screen([b"7", b"q"])
    run_screen(screen, term)
    assert w.actions() == []
    assert "7번 항목이 없습니다" in screen.message


LONG_REASON = "agy usage: " + "로그인 정보가 만료되어 다시 로그인해야 합니다 " * 3 + "(끝)"


def test_todo_agy_login_shows_full_text_and_steps(paths):
    view = make_view(decisions=(), agy_login_needed=True, agy_login_reason=LONG_REASON)
    w = World(paths, view)
    screen, term = w.screen([b"1", b"x", b"q"])
    run_screen(screen, term)
    text = term.text()
    assert "== 지금 할 일 1 ==" in text and "agy 로그인 필요" in text
    assert "자세한 이유: " + " ".join(LONG_REASON.split()) in text  # the board cut it at 60
    assert "Google 계정으로 로그인합니다" in text and "꺼 둔 agy offering을 다시 켭니다" in text
    # orch's login home (owner decision 2026-12-07), not a plain `agy` in the person's HOME
    assert "orch-p0 agy-login" in text and "agy를 실행합니다" not in text
    assert "이 항목에는 아직 고를 동작이 없습니다" not in text
    assert w.actions() == [] and screen.outcome is None and screen.message == ""


def test_todo_cli_refused_shows_what_happens_next(paths):
    view = make_view(
        decisions=(),
        cli_refused=(CliRefusedView("claude", "9.9.9", "2.1.338", "--help에서 플래그 2개가 빠짐"),),
    )
    w = World(paths, view)
    screen, term = w.screen([b"1", b"x", b"q"])
    run_screen(screen, term)
    text = term.text()
    assert "claude 새 9.9.9 버전은 쓰지 않습니다: --help에서 플래그 2개가 빠짐" in text
    assert "자세한 이유" not in text  # the board already showed all of it
    assert "자기 사본으로 계속 일합니다" in text and "무료 검사" in text
    assert w.actions() == []


def test_todo_cli_refused_with_no_copy_names_the_versions_to_install(paths):
    """I2: nothing pinned and the CLI outside tested_versions: orch has no copy to keep
    working with, so the page names the tested versions and what turns the offerings on."""
    from orch.cliver import CAPABILITIES

    view = make_view(
        decisions=(),
        cli_refused=(
            CliRefusedView("claude", "2.1.338", None, "시험한 범위 밖이고 비교할 고정 버전이 없음"),
        ),
    )
    w = World(paths, view)
    screen, term = w.screen([b"1", b"x", b"q"])
    run_screen(screen, term)
    text = term.text()
    assert "자기 사본으로 계속 일합니다" not in text and "따로 없어도 됩니다" not in text
    assert "자기 사본이 없어" in text and CAPABILITIES["claude"].tested_versions in text
    assert "다시 켭니다" in text
    assert w.actions() == []


def test_todo_item_of_an_unknown_kind_shows_its_text(paths):
    from orch.human.render import TodoItem

    w = World(paths)
    screen, term = w.screen([b"x", b"q"])
    screen.refresh()
    screen.todo_flow(TodoItem(number=3, kind="later_kind", target_id=None, label_ko="새 종류 안내", op=None))
    run_screen(screen, term)
    assert "== 지금 할 일 3 ==" in term.text() and "새 종류 안내" in term.text()
    assert w.actions() == []


# --------------------------------------------------------------------------- input box


def test_negated_sentence_does_not_execute(paths):
    w = World(paths)
    screen, term = w.screen([paste("L1 보류 풀지 마"), ENTER, ESC, b"q"])
    run_screen(screen, term)
    assert w.actions() == []
    assert "부정하는 말" in term.text()
    assert screen.outcome == "cancelled"


def test_negated_sentence_offers_menu(paths):
    w = World(paths)
    screen, term = w.screen([b"/", paste("멈추지 마"), ENTER, b"m", b"x", b"q"])
    run_screen(screen, term)
    assert w.actions() == []
    assert "도움말" in term.text()


def test_typed_sentence_runs_after_confirm(paths):
    w = World(paths)
    screen, term = w.screen([paste("L1 보류 풀어"), ENTER, ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("unhold", validate_args(Op.UNHOLD, {"target": "L1"}))]


def test_sentence_with_unknown_id_is_not_run(paths):
    w = World(paths)
    screen, term = w.screen([paste("L9 보류 풀어"), ENTER, ESC, b"q"])
    run_screen(screen, term)
    assert w.actions() == []


def test_pasted_secret_is_not_kept_or_shown(paths):
    w = World(paths)
    screen, term = w.screen([b"/", paste(f"키는 {FAKE_TOKEN}"), ENTER, b"q"])
    screen.step()  # draw, "/" -> input mode
    screen.step()  # the paste
    assert screen.buffer == "" and screen.mode == "main"
    assert screen.message == SECRET_HINT_KO
    screen.run()
    assert w.actions() == []
    assert FAKE_TOKEN not in term.text()
    assert FAKE_TOKEN[:16] not in term.text()


def test_typed_secret_is_dropped(paths):
    w = World(paths)
    keys = [bytes([c]) for c in FAKE_TOKEN.encode()]
    # the token's tail holds "q" and digits: swallowed, not read as shortcuts
    screen, term = w.screen([b"/", *keys, ENTER, b"q"])
    run_screen(screen, term)
    assert screen.buffer == "" and not screen.swallow
    assert w.actions() == []
    assert FAKE_TOKEN not in term.text()
    assert screen.message == SECRET_HINT_KO


def test_swallow_ends_on_a_quiet_interval(paths):
    w = World(paths)
    screen, term = w.screen([paste(FAKE_TOKEN), b"x9q", TICK, b"q"])
    run_screen(screen, term)
    assert w.actions() == []


def test_multiline_paste_does_not_submit(paths):
    w = World(paths)
    screen, term = w.screen([paste("멈춰\n전체 멈춰\n"), b"abc\rdef", TICK, ESC, b"q"])
    screen.step()
    assert screen.mode == "input" and screen.buffer == "멈춰\n전체 멈춰\n"
    screen.step()  # unbracketed burst with a CR inside: still text
    assert screen.buffer.endswith("abc\rdef")
    screen.step()
    assert w.actions() == []
    assert "멈춰↵전체 멈춰↵" in term.text()
    screen.run()
    assert w.actions() == [] and screen.buffer == ""


def test_new_goal_from_input_box(paths, tmp_path):
    w = World(paths, goal_add={"goal_id": "G5", "repo_id": "R1", "state": "needs_cards"})
    screen, term = w.screen(
        [paste("목표: 로그인 화면 고치기"), ENTER, ENTER, ENTER, b"q"], cwd=lambda: str(tmp_path)
    )
    run_screen(screen, term)
    assert w.actions() == [
        (
            "goal_add",
            validate_args(Op.GOAL_ADD, {"repo": str(tmp_path.resolve()), "prompt": "로그인 화면 고치기"}),
        )
    ]
    assert "G5" in screen.message


# --------------------------------------------------------------------------- other keys


def test_help_and_quit(paths):
    w = World(paths)
    screen, term = w.screen([b"?", b"x", b"q"])
    run_screen(screen, term)
    assert "orch stop" in term.text()
    assert screen.done


def test_eof_quits(paths):
    w = World(paths)
    screen, term = w.screen([b"\x04"])
    run_screen(screen, term)
    assert screen.done


def test_refresh_every_two_seconds(paths):
    w = World(paths)
    screen, term = w.screen([TICK, TICK, b"q"])
    run_screen(screen, term)
    assert w.client.ops().count("top") == 3
    assert set(w.client.timeouts) == {1.5}


def test_board_from_db_when_manager_down(paths):
    w = World(paths)
    w.client.down = True
    screen, term = w.screen([b"q"], start_manager=lambda pp: 99)
    run_screen(screen, term)
    assert "상태를 읽을 수 없습니다" in term.text() and "m 관리 프로그램 띄우기" in term.text()
    assert not screen.live


def test_start_manager_from_screen(paths):
    started: list = []
    w = World(paths)
    w.client.down = True
    screen, term = w.screen([b"m", b"1", b"q"], start_manager=lambda pp: started.append(pp) or 4242)
    run_screen(screen, term)
    assert started == [paths]
    assert "4242" in screen.message


def test_events_and_attempt_log(paths):
    w = World(
        paths,
        events={
            "events": [
                {"id": "E3", "ts": T0, "level": "warn", "kind": "held", "subject_ids": {"card": "C00001"}}
            ]
        },
        log_attempt={"attempt_id": "A7", "text": "line one\n\x1b]52;c;ZXZpbA==\x07line two\n"},
    )
    screen, term = w.screen([b"e", b"a", paste("A7"), ENTER, b"x", b"q"])
    run_screen(screen, term)
    out = term.text()
    assert "E3" in out and "card=C00001" in out
    assert "line two" in out and "\x1b]52" not in out
    assert ("log_attempt", {"attempt_id": "A7"}) in w.client.calls


def test_goal_cancel_from_list(paths):
    w = World(
        paths, goal_list={"goals": [{"id": "G1", "repo_id": "R1", "state": "active", "prompt": "검색"}]}
    )
    screen, term = w.screen([b"g", b"4", b"1", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions()[-1] == ("goal_cancel", {"goal_id": "G1"})


def test_settings_offering_disable(paths):
    _db(paths)
    w = World(paths)
    screen, term = w.screen([b"o", b"1", b"1", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("offering_disable", validate_args(Op.OFFERING_DISABLE, {"offering_id": OFF}))]


def test_settings_cred_runs_security_in_cooked_mode(paths):
    from orch.creds import keychain_add_argv

    seen: list = []
    w = World(paths)
    screen, term = w.screen([b"o", b"2", b"q"], run_attached=lambda argv: seen.append(list(argv)) or 0)
    run_screen(screen, term)
    assert seen == [keychain_add_argv("claude-setup-token")]
    assert w.actions() == [("cred_add", validate_args(Op.CRED_ADD, {"kind": "claude-setup-token"}))]
    assert term.events.index("cooked_on") < term.events.index("cooked_off")
    assert "키체인에 넣었습니다" in screen.message


def test_todo_notice_with_cred_add_opens_the_token_step(paths):
    """A manager notice offering op cred_add (DB schema 3, the setup-token to-dos) runs the
    same token step as settings."""
    from orch.creds import keychain_add_argv
    from orch.human.render import NoticeView

    notice = NoticeView(
        key="token_missing",
        kind="token_missing",
        level="warn",
        text_ko="Claude 토큰이 없습니다",
        op="cred_add",
    )
    seen: list = []
    w = World(paths, make_view(decisions=(), notices=(notice,)))
    screen, term = w.screen([b"1", b"q"], run_attached=lambda argv: seen.append(list(argv)) or 0)
    run_screen(screen, term)
    assert seen == [keychain_add_argv("claude-setup-token")]
    assert w.actions() == [("cred_add", validate_args(Op.CRED_ADD, {"kind": "claude-setup-token"}))]
    assert "키체인에 넣었습니다" in screen.message


def test_policy_apply_from_settings(paths):
    plan = "cd" * 32
    w = World(paths, policy_diff={"plan_hash": plan, "changed": True, "diff": "--- a/x\n+++ b/x\n+y"})
    screen, term = w.screen([b"o", b"3", b"1", ENTER, b"q"])
    run_screen(screen, term)
    assert w.actions() == [("policy_diff", {}), ("policy_apply", {"plan_hash": plan})]
    assert "바뀐 파일 1개" in term.text()


def test_card_file_from_todo(paths, tmp_path):
    import json

    cards = [
        {
            "slug": "CH",
            "kind": "chore",
            "title": "fixtures",
            "instructions": "add fixtures",
            "owns_paths": ["tests/fixtures/**"],
            "done_criteria": [{"runner": "pytest", "argv": ["pytest", "tests/fixtures"]}],
        }
    ]
    (tmp_path / "cards.json").write_text(json.dumps(cards))
    w = World(
        paths, view=make_view(decisions=(), goals_needing_cards=("G2",)), card_add={"card_ids": ["C00009"]}
    )
    screen, term = w.screen([b"1", paste("cards.json"), ENTER, ENTER, b"q"], cwd=lambda: str(tmp_path))
    run_screen(screen, term)
    [(op, args)] = w.actions()
    assert op == "card_add" and args["goal_id"] == "G2"
    assert "카드 1장" in term.text()


# --------------------------------------------------------------------------- summaries from the DB


def _db(paths) -> None:
    from orch.model import Offering

    paths.state_root.mkdir(parents=True, exist_ok=True)
    c = open_db(paths.db)
    migrate(c)
    repo.insert_repo(c, Repo(id="R1", source_path="/work/x", canonical_path="/state/R1.git"), now=T0)
    repo.insert_goal(c, Goal(id="G1", repo_id="R1", prompt="p", state=GoalState.ACTIVE), now=T0)
    lid = repo.create_lineage(c, "R1", now=T0)
    spec = CardSpec(slug="b", kind=CardKind.BUILD, title="검색 순서 구현", instructions="i")
    repo.insert_cards(
        c,
        [Card(id="C00001", goal_id="G1", repo_id="R1", lineage_id=lid, spec=spec, state=CardState.HELD)],
        now=T0,
    )
    repo.add_strike(c, lid, now=T0)
    repo.add_strike(c, lid, now=T0)
    repo.add_strike(c, lid, now=T0)
    repo.hold_lineage(c, lid, "3연속 실패", now=T0)
    repo.insert_attempt(
        c,
        AttemptRecord(
            id="A1",
            card_id="C00001",
            lineage_id=lid,
            role=RoleName.BUILD,
            offering_id=OFF,
            host_id="mac",
            base_sha="b" * 40,
            start_tree="t" * 40,
            started_at=T0 - 100,
        ),
    )
    repo.upsert_offerings(
        c,
        [
            Offering(
                id=OFF,
                harness="claude",
                route="claude_plan",
                model_alias="default",
                model="opus",
                effort="high",
                model_vendor="anthropic",
                limit_owner="anthropic:subscription",
            )
        ],
        now=T0,
    )
    c.close()


def test_unhold_summary_comes_from_db(paths):
    _db(paths)
    w = World(paths)
    screen, _ = w.screen([])
    screen.refresh()
    text = screen.summary_for(Op.UNHOLD, {"target": "L1"})
    assert "계보 L1: 연속 실패 3번, 보류 이유: 3연속 실패" in text
    assert "C00001 보류" in text and "A1" in text and "판정 없음" in text


def test_stop_card_summary_comes_from_db(paths):
    _db(paths)
    w = World(paths)
    screen, _ = w.screen([])
    screen.refresh()
    text = screen.summary_for(Op.STOP, validate_args(Op.STOP, {"scope": "card", "target": "C00001"}))
    assert "검색 순서 구현" in text and "보류" in text


def test_stop_vendor_summary_counts_from_db(paths):
    _db(paths)
    w = World(paths)
    screen, _ = w.screen([])
    screen.refresh()
    text = screen.summary_for(Op.STOP, validate_args(Op.STOP, {"scope": "vendor", "target": "anthropic"}))
    assert "시도 2개" in text  # both board attempts use the anthropic offering


def test_summary_without_db_says_na(paths):
    w = World(paths)
    screen, _ = w.screen([])
    screen.refresh()
    assert "n/a" in screen.summary_for(Op.UNHOLD, {"target": "L1"})


# --------------------------------------------------------------------------- orch "<하려는 말>"


def test_one_shot_runs_after_confirm(paths):
    w = World(paths)
    screen, term = w.screen([ENTER], fullscreen=False)
    assert screen.one_shot("L1 보류 풀어") == 0
    assert w.actions() == [("unhold", validate_args(Op.UNHOLD, {"target": "L1"}))]


def test_one_shot_negated_asks_menu(paths):
    w = World(paths)
    screen, term = w.screen([b"m"], fullscreen=False)
    assert screen.one_shot("멈추지 마") is None
    assert w.actions() == []


def test_one_shot_manager_down(paths):
    w = World(paths, unhold=ManagerUnavailable())
    screen, term = w.screen([ENTER], fullscreen=False)
    assert screen.one_shot("L1 보류 풀어") == 3


def test_one_shot_refused(paths):
    w = World(paths, unhold=HumanError("refused", "보류 중이 아닙니다"))
    screen, term = w.screen([ENTER], fullscreen=False)
    assert screen.one_shot("L1 보류 풀어") == 1
    assert "보류 중이 아닙니다" in term.text()


def test_one_shot_secret(paths):
    w = World(paths)
    screen, term = w.screen([], fullscreen=False)
    assert screen.one_shot(FAKE_TOKEN) == 1
    assert FAKE_TOKEN not in term.text()
    assert w.actions() == []
