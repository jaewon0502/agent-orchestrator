"""Review fixes in the person's side (cluster "human"): R52/R53 word table, R96 watchdog,
R103 setup guide, R51/R62 and R42 texts on the home screen and the CLI."""

from __future__ import annotations

import os

import pytest

from cli_fakes import FakeIO, short_paths
from orch.cli.fmt import result_ko
from orch.cli.setup import SetupGuide, load_state, needs_setup, save_state
from orch.control.init import init as control_init
from orch.human.protocol import Op
from orch.human.render import StopView
from orch.human.wordtable import Action, Ambiguous, interpret
from orch.manager import watch
from orch.peercheck import ProcRow
from test_cli_home import World as HomeWorld
from test_cli_home import make_view
from test_cli_setup import Rig

# --------------------------------------------------------------------------- R52


@pytest.mark.parametrize(
    "text",
    [
        "L42 보류 해제하지는 마",
        "L42 보류 풀지도 마",
        "L42 보류 해제는 말아 줘",
        "L42 보류 해제 마세요",
        "L42 보류 해제는 나중에",
        "C00001 제외하고 멈춰",
        "C00001 빼고 멈춰",
        "stop everything except C00001",
        "C00001 but not C00002 stop",
    ],
)
def test_negation_exclusion_and_deferral_never_act(text):
    got = interpret(text)
    assert isinstance(got, Ambiguous) and got.candidates == (), got


# --------------------------------------------------------------------------- R53


@pytest.mark.parametrize(
    "text, op",
    [
        ("C1 멈춰", Op.STOP),
        ("c00001 멈춰", Op.STOP),
        ("1번 카드 멈춰", Op.STOP),
        ("claude 멈춰", Op.STOP),
        ("openai 멈춰", Op.STOP),
        ("claude.claude_plan.opus.HIGH 멈춰", Op.STOP),
        ("카드 멈춰", Op.STOP),
        ("C1 재개", Op.RESUME),
        ("claude 다시 시작", Op.RESUME),
    ],
)
def test_unread_target_never_widens_to_all(text, op):
    got = interpret(text)
    assert isinstance(got, Ambiguous), got
    # "all" is only a candidate the person picks on purpose.
    assert got.candidates == (Action(op, None, "all"),)


@pytest.mark.parametrize("text", ["G3 취소됐어?", "정지된 카드 보여줘", "반영됐어?", "반영됐어", "취소했어?"])
def test_questions_are_not_orders(text):
    got = interpret(text)
    assert isinstance(got, Ambiguous) and got.candidates == (), got


@pytest.mark.parametrize(
    "text, want",
    [
        ("멈춰", Action(Op.STOP, None, "all")),
        ("stop now", Action(Op.STOP, None, "all")),
        ("please stop everything", Action(Op.STOP, None, "all")),
        ("다 멈춰!", Action(Op.STOP, None, "all")),
        ("재개", Action(Op.RESUME, None, "all")),
        ("C00001 멈춰", Action(Op.STOP, "C00001", "card")),
        ("L42 보류 해제", Action(Op.UNHOLD, "L42")),
    ],
)
def test_plain_orders_still_act(text, want):
    assert interpret(text) == want


# --------------------------------------------------------------------------- R96


def test_fresh_lock_beats_an_old_heartbeat():
    d = watch.decide(now=1000.0, heartbeat_at=1000.0 - 600, started_at=999.0, pid=7, is_manager=True)
    assert not d.kill
    # A live manager that stopped ticking long after its start is still killed.
    d = watch.decide(now=1000.0, heartbeat_at=1000.0 - 600, started_at=0.0, pid=7, is_manager=True)
    assert d.kill


def test_the_watchdog_itself_is_not_the_manager():
    me = os.getpid()

    def table(args):
        return lambda: {
            me: ProcRow(pid=me, ppid=1, pgid=me, uid=os.getuid(), tty=None, comm="python", args=args)
        }

    assert watch.is_our_manager(me, table=table("/usr/bin/python3 -m orch.manager"))
    assert not watch.is_our_manager(me, table=table("/usr/bin/python3 -m orch.manager.watch"))


# --------------------------------------------------------------------------- R103


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


def _at_resident(paths):
    control_init(paths)
    save_state(paths, {"init": "done", "claude_token": "done", "agy_login": "done", "control_files": "done"})


def test_enter_registers_launch_agents(paths):
    _at_resident(paths)
    rig = Rig(paths)
    guide = SetupGuide(paths, *_io(rig, ["", b"\r"]))
    assert guide.run() is True
    assert rig.installed == [paths] and rig.started == []
    assert load_state(paths)["resident"] == "done"


def test_background_start_without_launchd_is_not_done(paths):
    _at_resident(paths)
    rig = Rig(paths)
    guide = SetupGuide(paths, *_io(rig, ["n", "y", b"\r"]))
    assert guide.run() is True
    assert rig.installed == [] and rig.started == [paths]
    assert load_state(paths)["resident"] == "skipped"
    assert not needs_setup(paths)


def _io(rig, answers):
    return FakeIO(answers), rig.deps()


# --------------------------------------------------------------------------- R51 / R62, R42 texts


def test_unpause_confirmation_names_the_stops_it_keeps(paths):
    view = make_view(
        paused=True,
        stops=(StopView("card", "C00001", 1.0), StopView("vendor", "google", 1.0)),
    )
    w = HomeWorld(paths, view)
    screen, _ = w.screen([])
    screen.refresh()
    text = screen.summary_for(Op.RESUME, {"scope": "all"})
    assert "풀리는 것: 큐 일시정지." in text
    assert "정지 2개는 그대로 둡니다" in text


def test_result_lines_for_kept_stops_and_a_pending_goal():
    line = result_ko(Op.RESUME, {"scope": "all"}, {"lifted": 0, "cards": 0, "kept": 2})
    assert "정지 2개는 그대로 둡니다" in line
    assert "그대로" not in result_ko(Op.RESUME, {"scope": "all"}, {"lifted": 1, "cards": 0, "kept": 0})
    line = result_ko(
        Op.GOAL_ADD, {}, {"goal_id": "G4", "repo_id": "R2", "state": "importing", "pending": True}
    )
    assert "G4" in line and "R2" in line and "가져오는 중" in line and "orch goal show G4" in line
    assert "넣었습니다" in result_ko(
        Op.GOAL_ADD, {}, {"goal_id": "G4", "repo_id": "R2", "state": "needs_cards"}
    )
