"""`orch`, `orch stop` and the internal commands (DESIGN §11.2, §18.1, §19.3).

No terminal, no real manager, no security/launchctl: a FakeClient or a real
HumanServer with a fake handler on a short /tmp socket path.
"""

from __future__ import annotations

import json
import os
import stat
from pathlib import Path

import pytest

from cli_fakes import FAKE_TOKEN, Clock, FakeClient, err_of, make_ctx, out_of, short_paths
from orch import cli
from orch.cli.commands import HELP_KO, STOP_HELP_KO, run
from orch.creds import keychain_add_argv
from orch.human import protocol as p
from orch.human.client import HumanError
from orch.human.protocol import Op, validate_args
from orch.human.render import AttemptView, DecisionView, TopView, render_status
from orch.human.server import HumanServer
from orch.human.wordtable import SECRET_HINT_KO
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict

T0 = 2_000_000.0


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


def view(**kw) -> TopView:
    base = dict(
        now=T0,
        merged=3,
        running=1,
        judging=0,
        merge_queue=0,
        attempts=(
            AttemptView("A7", "C00002", "running", "build", "claude.claude_plan.default.high", "mac", T0),
        ),
        decisions=(DecisionView("lineage_held", "L1", "3연속 실패"),),
    )
    base.update(kw)
    return TopView(**base)


def norm(op: Op, args: dict) -> dict:
    return validate_args(op, args)


# --------------------------------------------------------------------------- isolation (conftest)


def test_default_paths_never_reach_the_real_orch_state():
    """tests/conftest.py: Paths.default() (the CLI context, the manager, the P0 checks'
    cliver store) resolves under a per-test directory, never the person's real roots."""
    from orch.cli.context import Context

    real = Path.home()
    ctx_paths = Context.default().paths
    for root in (ctx_paths.state_root, ctx_paths.config_root, ctx_paths.cli_store):
        assert not root.is_relative_to(real / ".local" / "state")
        assert not root.is_relative_to(real / ".config")
    assert os.environ["ORCH_STATE_HOME"] == str(ctx_paths.state_root)


# --------------------------------------------------------------------------- help


def test_help_mentions_only_orch_and_orch_stop(paths):
    ctx = make_ctx(paths)
    assert run(["--help"], ctx) == 0
    text = out_of(ctx)
    assert text == HELP_KO
    commands = {line.split()[:2][-1] for line in text.splitlines() if line.strip().startswith("orch")}
    assert commands <= {"orch", "홈", "stop", '"<하려는'}
    for internal in ("goal", "card", "policy", "unhold", "resume", "cred", "offering", "events", "init"):
        assert f"orch {internal}" not in text
    assert "orch stop" in text and "orch " in text


def test_stop_help(paths):
    ctx = make_ctx(paths)
    assert run(["stop", "--help"], ctx) == 0
    assert out_of(ctx) == STOP_HELP_KO


def test_main_help_goes_to_stdout(capsys):
    assert cli.main(["-h"]) == 0
    assert capsys.readouterr().out == HELP_KO


def test_unknown_option_is_a_usage_error(paths):
    ctx = make_ctx(paths)
    assert run(["--frobnicate"], ctx) == 2
    assert "모르는 옵션" in err_of(ctx)


# --------------------------------------------------------------------------- orch stop, live manager


def _peer(conn):
    return PeerIdentity(pid=4242, uid=os.getuid()), PeerVerdict(PeerLevel.OPERATE, ())


class _Handler:
    def __init__(self, answers=None):
        self.calls: list[p.Request] = []
        self.answers = answers or {}

    def __call__(self, req, ctx):
        self.calls.append(req)
        ans = self.answers.get(req.op.value)
        if callable(ans):
            return ans(req, ctx)
        return p.ok(req.id, ans if ans is not None else {})


def _server(paths, handler) -> HumanServer:
    srv = HumanServer(
        paths.human_socket, handler, peer_check=_peer, identity=None, tty_of_pid=lambda pid: None
    )
    srv.start()
    return srv


def test_orch_stop_reaches_live_manager(paths):
    handler = _Handler({"stop": {"scope": "all", "target": None, "attempts": 2}})
    srv = _server(paths, handler)
    try:
        ctx = make_ctx(paths)  # real HumanClient on paths.human_socket
        assert run(["stop"], ctx) == 0
    finally:
        srv.close()
    assert [r.op for r in handler.calls] == [Op.STOP]
    assert handler.calls[0].args == norm(Op.STOP, {"scope": "all"})
    assert "멈춘 시도 2개" in out_of(ctx)
    assert not os.path.lexists(paths.stop_request)


def test_orch_stop_partial_reaches_live_manager(paths):
    handler = _Handler()
    srv = _server(paths, handler)
    try:
        ctx = make_ctx(paths)
        assert run(["stop", "--card", "C00001"], ctx) == 0
        assert run(["stop", "--vendor", "google"], ctx) == 0
    finally:
        srv.close()
    assert [r.args for r in handler.calls] == [
        norm(Op.STOP, {"scope": "card", "target": "C00001"}),
        norm(Op.STOP, {"scope": "vendor", "target": "google"}),
    ]


def test_orch_stop_uses_short_timeout(paths):
    client = FakeClient()
    ctx = make_ctx(paths, client=client)
    assert run(["stop"], ctx) == 0
    assert client.timeouts == [3.0]


# --------------------------------------------------------------------------- orch stop, no manager


def test_orch_stop_without_manager_leaves_stop_request(paths):
    ctx = make_ctx(paths, clock=Clock(T0))  # no server listening on paths.human_socket
    assert run(["stop"], ctx) == 3
    st = os.lstat(paths.stop_request)
    assert stat.S_ISREG(st.st_mode) and stat.S_IMODE(st.st_mode) == 0o600
    body = json.loads(Path(paths.stop_request).read_text())
    assert body == {"v": 1, "scope": "all", "requested_at": T0}
    err = err_of(ctx)
    assert "정지 요청 파일" in err and "전체 정지" in err


def test_orch_stop_keeps_existing_request(paths):
    paths.state_root.mkdir(parents=True)
    Path(paths.stop_request).write_text("earlier\n")
    os.chmod(paths.stop_request, 0o600)
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["stop"], ctx) == 3
    assert Path(paths.stop_request).read_text() == "earlier\n"
    assert "이미 있어" in err_of(ctx)


def test_orch_stop_refuses_symlink(paths, tmp_path):
    paths.state_root.mkdir(parents=True)
    victim = tmp_path / "victim"
    victim.write_text("keep")
    os.symlink(victim, paths.stop_request)
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["stop"], ctx) == 3
    assert victim.read_text() == "keep"
    assert os.path.islink(paths.stop_request)
    assert "심볼릭 링크" in err_of(ctx)


def test_orch_stop_partial_without_manager_fails_without_file(paths):
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["stop", "--offering", "claude.claude_plan.default.high"], ctx) == 3
    assert not os.path.lexists(paths.stop_request)
    assert "하지 못했습니다" in err_of(ctx)


def test_orch_stop_busy_manager_also_leaves_file(paths):
    client = FakeClient({"stop": HumanError("busy", "바쁩니다")})
    ctx = make_ctx(paths, client=client)
    assert run(["stop"], ctx) == 3
    assert os.path.lexists(paths.stop_request)


def test_orch_stop_refused_partial(paths):
    client = FakeClient({"stop": HumanError("not_found", "없는 카드입니다")})
    ctx = make_ctx(paths, client=client)
    assert run(["stop", "--card", "C00009"], ctx) == 1
    assert not os.path.lexists(paths.stop_request)


def test_orch_stop_bad_target_is_usage_error(paths):
    ctx = make_ctx(paths, client=FakeClient())
    assert run(["stop", "--card", "not-an-id"], ctx) == 2
    assert run(["stop", "--card", "C00001", "--vendor", "google"], ctx) == 2


# --------------------------------------------------------------------------- orch without a terminal


def test_no_tty_orch_prints_status_only(paths):
    v = view()
    client = FakeClient({"status": {"view": v.to_dict()}})
    ctx = make_ctx(paths, interactive=False, client=client)
    assert run([], ctx) == 0
    assert out_of(ctx) == render_status(v)
    assert client.ops() == ["status"]
    assert not paths.state_root.exists()  # no setup, no files


def test_no_tty_orch_without_manager_or_db(paths):
    ctx = make_ctx(paths, interactive=False, client=FakeClient(down=True))
    assert run([], ctx) == 3
    assert out_of(ctx) == ""
    assert "상태를 읽을 수 없습니다" in err_of(ctx)
    assert not paths.state_root.exists()


def test_no_tty_orch_reads_db_when_manager_is_down(paths):
    from orch.store.db import migrate, open_db

    paths.state_root.mkdir(parents=True)
    c = open_db(paths.db)
    migrate(c)
    c.close()
    ctx = make_ctx(paths, interactive=False, client=FakeClient(down=True))
    assert run([], ctx) == 0
    assert out_of(ctx)
    assert "관리 프로그램이 답하지 않습니다" in err_of(ctx)


def test_sentence_without_tty_refuses_and_prints_status(paths):
    client = FakeClient({"status": {"view": view().to_dict()}})
    ctx = make_ctx(paths, interactive=False, client=client)
    assert run(["L1 보류 풀어"], ctx) == 1
    assert client.ops() == ["status"]
    assert "조작하지 않았습니다" in err_of(ctx)
    assert out_of(ctx) == render_status(view())


def test_sentence_with_secret_is_dropped(paths):
    client = FakeClient()
    ctx = make_ctx(paths, interactive=True, client=client)
    assert run([f"토큰 {FAKE_TOKEN} 넣어"], ctx) == 1
    assert client.tried == []
    assert SECRET_HINT_KO in err_of(ctx)
    assert FAKE_TOKEN not in out_of(ctx) + err_of(ctx)


def test_sentence_before_setup_asks_for_orch(paths):
    ctx = make_ctx(paths, interactive=True, client=FakeClient())
    assert run(["멈춰"], ctx) == 1
    assert "먼저 orch" in err_of(ctx)


# --------------------------------------------------------------------------- internal commands


PLAN = "ab" * 32
CARDS = [
    {
        "slug": "CH",
        "kind": "chore",
        "title": "fixtures",
        "instructions": "add fixtures",
        "owns_paths": ["tests/fixtures/**"],
        "done_criteria": [{"runner": "pytest", "argv": ["pytest", "tests/fixtures"]}],
    }
]


@pytest.mark.parametrize(
    ("argv", "expected"),
    [
        (
            ["goal", "add", "R1", "--prompt", "로그인 고치기"],
            [("goal_add", {"repo": "R1", "prompt": "로그인 고치기"})],
        ),
        (
            ["goal", "add", "R1", "--prompt", "x", "--milestone", "m1"],
            [("goal_add", {"repo": "R1", "prompt": "x", "milestone": "m1"})],
        ),
        (["goal", "list"], [("goal_list", {})]),
        (["goal", "show", "G1"], [("goal_show", {"goal_id": "G1"})]),
        (["goal", "cancel", "G1"], [("goal_cancel", {"goal_id": "G1"})]),
        (["status"], [("status", {})]),
        (["top", "--once"], [("top", {})]),
        (["events"], [("events", {"limit": 50})]),
        (["events", "--level", "warn", "--limit", "5"], [("events", {"level": "warn", "limit": 5})]),
        (["log", "attempt", "A3"], [("log_attempt", {"attempt_id": "A3"})]),
        (["policy", "diff"], [("policy_diff", {})]),
        (["policy", "apply", "--plan-hash", PLAN], [("policy_apply", {"plan_hash": PLAN})]),
        (["pause"], [("pause", {})]),
        (["stop"], [("stop", {"scope": "all"})]),
        (["stop", "--vendor", "google"], [("stop", {"scope": "vendor", "target": "google"})]),
        (["resume"], [("resume", {"scope": "all"})]),
        (["resume", "--card", "C00001"], [("resume", {"scope": "card", "target": "C00001"})]),
        (["resume", "--offering", "o.p.d.h"], [("resume", {"scope": "offering", "target": "o.p.d.h"})]),
        (["unhold", "L1"], [("unhold", {"target": "L1"})]),
        (["unhold", "C00004", "--note", "확인함"], [("unhold", {"target": "C00004", "note": "확인함"})]),
        (["offering", "enable", "o.p.d.h"], [("offering_enable", {"offering_id": "o.p.d.h"})]),
        (
            ["offering", "disable", "o.p.d.h", "--reason", "느림"],
            [("offering_disable", {"offering_id": "o.p.d.h", "reason": "느림"})],
        ),
    ],
)
def test_internal_commands_map_to_ops(paths, argv, expected):
    client = FakeClient(
        {
            "policy_diff": {"plan_hash": PLAN, "changed": True, "diff": "+x"},
            "status": {"view": view().to_dict()},
            "top": {"view": view().to_dict()},
        }
    )
    ctx = make_ctx(paths, client=client)
    assert run(argv, ctx) == 0, err_of(ctx)
    assert client.calls == [(op, norm(Op(op), args)) for op, args in expected]


def test_policy_apply_diffs_first(paths):
    client = FakeClient({"policy_diff": {"plan_hash": PLAN, "changed": True, "diff": "--- a\n+++ b\n+x"}})
    ctx = make_ctx(paths, client=client)
    assert run(["policy", "apply"], ctx) == 0
    assert client.calls == [("policy_diff", {}), ("policy_apply", {"plan_hash": PLAN})]
    assert PLAN in out_of(ctx) and "+x" in out_of(ctx)


def test_policy_apply_nothing_changed(paths):
    client = FakeClient({"policy_diff": {"plan_hash": PLAN, "changed": False}})
    ctx = make_ctx(paths, client=client)
    assert run(["policy", "apply"], ctx) == 0
    assert client.ops() == ["policy_diff"]


def test_goal_add_with_path_and_file(paths, tmp_path):
    repo_dir = tmp_path / "work"
    repo_dir.mkdir()
    (tmp_path / "goal.md").write_text("목표 설명\n둘째 줄\n")
    client = FakeClient({"goal_add": {"goal_id": "G3", "repo_id": "R2", "state": "needs_cards"}})
    ctx = make_ctx(paths, client=client, cwd=lambda: str(tmp_path))
    assert run(["goal", "add", "work", "--file", "goal.md"], ctx) == 0
    assert client.calls == [
        ("goal_add", norm(Op.GOAL_ADD, {"repo": str(repo_dir.resolve()), "prompt": "목표 설명\n둘째 줄\n"}))
    ]
    assert "G3" in out_of(ctx)


def test_goal_add_missing_repo_dir(paths, tmp_path):
    client = FakeClient()
    ctx = make_ctx(paths, client=client, cwd=lambda: str(tmp_path))
    assert run(["goal", "add", "nowhere", "--prompt", "x"], ctx) == 1
    assert client.tried == []


def test_card_add_reads_file(paths, tmp_path):
    text = json.dumps(CARDS, ensure_ascii=False)
    (tmp_path / "cards.json").write_text(text)
    client = FakeClient({"card_add": {"card_ids": ["C00010"]}})
    ctx = make_ctx(paths, client=client, cwd=lambda: str(tmp_path))
    assert run(["card", "add", "G1", "--file", "cards.json"], ctx) == 0
    assert client.calls == [("card_add", norm(Op.CARD_ADD, {"goal_id": "G1", "cards_json": text}))]
    assert "C00010" in out_of(ctx)


@pytest.mark.parametrize(
    "argv",
    [
        ["goal"],
        ["goal", "add", "R1"],
        ["goal", "add", "R1", "--prompt", "a", "--file", "b"],
        ["card", "add", "G1"],
        ["events", "--level", "loud"],
        ["cred", "add", "password"],
        ["offering", "toggle", "x"],
        ["resume", "--card", "C1", "--vendor", "google"],
    ],
)
def test_usage_errors_exit_2(paths, argv):
    client = FakeClient()
    ctx = make_ctx(paths, client=client)
    assert run(argv, ctx) == 2
    assert client.tried == []


def test_bad_args_from_validation_exit_2(paths):
    ctx = make_ctx(paths, client=FakeClient())
    assert run(["unhold", "A3"], ctx) == 2  # an attempt is not a lineage or card
    assert run(["log", "attempt", "C00001"], ctx) == 2


def test_manager_unavailable_exit_3(paths):
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["pause"], ctx) == 3
    assert run(["unhold", "L1"], ctx) == 3
    assert run(["policy", "diff"], ctx) == 3


def test_refused_exit_1(paths):
    client = FakeClient({"unhold": HumanError("refused", "보류 중이 아닙니다\n둘째 줄")})
    ctx = make_ctx(paths, client=client)
    assert run(["unhold", "L1"], ctx) == 1
    assert "보류 중이 아닙니다" in err_of(ctx) and "둘째 줄" in err_of(ctx)


def test_events_fall_back_to_db(paths):
    from orch import events as ev
    from orch.store.db import migrate, open_db

    paths.state_root.mkdir(parents=True)
    c = open_db(paths.db)
    migrate(c)
    ev.emit(c, "held", "warn", subject_ids={"card": "C00001"}, payload={"why": "x"}, now=T0)
    c.close()
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["events"], ctx) == 0
    assert "held" in out_of(ctx) and "card=C00001" in out_of(ctx)


def test_goal_list_falls_back_to_db(paths):
    from orch.model import Goal, GoalState, Repo
    from orch.store import repo
    from orch.store.db import migrate, open_db

    paths.state_root.mkdir(parents=True)
    c = open_db(paths.db)
    migrate(c)
    repo.insert_repo(c, Repo(id="R1", source_path="/work/x", canonical_path="/state/R1.git"), now=T0)
    repo.insert_goal(c, Goal(id="G1", repo_id="R1", prompt="검색 고치기", state=GoalState.ACTIVE), now=T0)
    c.close()
    ctx = make_ctx(paths, client=FakeClient(down=True))
    assert run(["goal", "list"], ctx) == 0
    assert "G1" in out_of(ctx) and "검색 고치기" in out_of(ctx)


# --------------------------------------------------------------------------- cred add, init


def test_cred_add_claude_token_runs_security_then_tells_manager(paths):
    seen: list[list[str]] = []
    client = FakeClient()
    ctx = make_ctx(
        paths, interactive=True, client=client, run_attached=lambda argv: seen.append(list(argv)) or 0
    )
    assert run(["cred", "add", "claude-setup-token", "--name", "main"], ctx) == 0
    assert seen == [keychain_add_argv("claude-setup-token")]
    assert client.calls == [("cred_add", norm(Op.CRED_ADD, {"kind": "claude-setup-token", "name": "main"}))]


def test_cred_add_keychain_failure(paths):
    client = FakeClient()
    ctx = make_ctx(paths, interactive=True, client=client, run_attached=lambda argv: 1)
    assert run(["cred", "add", "claude-setup-token"], ctx) == 1
    assert client.tried == []


@pytest.mark.parametrize(
    ("kind", "phase"),
    [
        ("anthropic-api", "P3"),
        ("gemini-api", "P3"),
        ("hf-token", "P5"),
        ("webhook", "P2"),
        ("codex-home", "꺼 둠"),
    ],
)
def test_cred_add_later_kinds_name_their_phase(paths, kind, phase):
    calls: list = []
    ctx = make_ctx(paths, interactive=True, client=FakeClient(), run_attached=lambda a: calls.append(a) or 0)
    if kind not in p.CRED_KINDS:
        pytest.skip(f"{kind} is not a protocol cred kind")
    assert run(["cred", "add", kind], ctx) == 1
    assert phase in err_of(ctx)
    assert calls == []


def test_cred_add_needs_a_terminal(paths):
    calls: list = []
    ctx = make_ctx(paths, interactive=False, client=FakeClient(), run_attached=lambda a: calls.append(a) or 0)
    assert run(["cred", "add", "claude-setup-token"], ctx) == 1
    assert calls == []


def test_init_needs_a_terminal(paths):
    ctx = make_ctx(paths, interactive=False)
    assert run(["init"], ctx) == 1
    assert not paths.state_root.exists()


def test_init_creates_layout(paths):
    ctx = make_ctx(paths, interactive=True)
    assert run(["init"], ctx) == 0
    assert paths.db.is_file() and paths.control_file("aliases.toml").is_file()
    assert str(paths.control) in out_of(ctx)
