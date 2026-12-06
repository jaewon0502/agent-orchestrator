"""orch.human.render: TopView from a read-only DB, the board, `orch status`, 지금 할 일."""

from __future__ import annotations

import json
import re
import unicodedata

import pytest

from orch.human.render import (
    PAUSE_KV_KEY,
    QUOTA_STALE_S,
    PlaceView,
    QuotaView,
    TopView,
    load_top_view,
    render_status,
    render_top,
    todo_items,
)
from orch.model import (
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    Goal,
    GoalState,
    MergeStatus,
    Offering,
    Repo,
    RoleName,
)
from orch.store import repo
from orch.store.db import migrate, open_db
from orch.store.repo import StopScope
from orch.types import Outcome

T0 = 2_000_000.0
FAKE_TOKEN = "sk-ant-oat01-" + "Zq9x" * 10  # token-shaped, not a real token
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
NASTY = f"3연속 실패\n\x1b]52;c;ZXZpbA==\x07검사‮FAIL <tag> {FAKE_TOKEN}"
OFF_CLAUDE = Offering(
    id="claude.claude_plan.default.high",
    harness="claude",
    route="claude_plan",
    model_alias="default",
    model="opus",
    effort="high",
    model_vendor="anthropic",
    limit_owner="anthropic:subscription",
)
OFF_AGY = Offering(
    id="agy.google_plan.default.high",
    harness="agy",
    route="google_plan",
    model_alias="default",
    model="gemini-x",
    effort="high",
    model_vendor="google",
    limit_owner="google:subscription",
)


def strip(text: str) -> str:
    return ANSI_RE.sub("", text)


def width(text: str) -> int:
    return sum(
        0 if unicodedata.combining(c) else 2 if unicodedata.east_asian_width(c) in ("W", "F") else 1
        for c in text
    )


def spec(slug: str) -> CardSpec:
    return CardSpec(slug=slug, kind=CardKind.BUILD, title=f"title {slug}", instructions="do it")


def card(cid: str, lineage: str, state: CardState, goal: str = "G1") -> Card:
    return Card(id=cid, goal_id=goal, repo_id="R1", lineage_id=lineage, spec=spec(cid.lower()), state=state)


@pytest.fixture
def db_path(tmp_path):
    path = tmp_path / "orch.db"
    c = open_db(path)
    migrate(c)
    c.close()
    return path


@pytest.fixture
def full_db(db_path):
    c = open_db(db_path)
    repo.insert_repo(
        c, Repo(id="R1", source_path="/work/example", canonical_path="/state/repos/R1.git"), now=T0
    )
    repo.insert_goal(c, Goal(id="G1", repo_id="R1", prompt="p", state=GoalState.ACTIVE), now=T0)
    repo.insert_goal(c, Goal(id="G2", repo_id="R1", prompt="q", state=GoalState.NEEDS_CARDS), now=T0)
    l1 = repo.create_lineage(c, "R1", now=T0)
    l2 = repo.create_lineage(c, "R1", now=T0)
    assert (l1, l2) == ("L1", "L2")
    repo.insert_cards(
        c,
        [
            card("C00001", "L1", CardState.HELD),
            card("C00002", "L2", CardState.RUNNING),
            card("C00003", "L2", CardState.JUDGING),
            card("C00004", "L2", CardState.READY),
            card("C00005", "L2", CardState.MERGED),
        ],
        now=T0,
    )
    repo.hold_lineage(c, "L1", NASTY, now=T0 - 300)
    assert repo.hold_card(c, "C00004", "blocked: 사람이 정할 일", now=T0 - 200)
    repo.insert_attempt(
        c,
        AttemptRecord(
            id="A1",
            card_id="C00002",
            lineage_id="L2",
            role=RoleName.BUILD,
            offering_id=OFF_CLAUDE.id,
            host_id="mac",
            base_sha="b" * 40,
            start_tree="t" * 40,
            started_at=T0 - 125,
        ),
    )
    repo.insert_attempt(
        c,
        AttemptRecord(
            id="A2",
            card_id="C00003",
            lineage_id="L2",
            role=RoleName.BUILD,
            offering_id=OFF_CLAUDE.id,
            host_id="mac",
            base_sha="b" * 40,
            start_tree="t" * 40,
            started_at=T0 - 900,
        ),
    )
    repo.finish_attempt(c, "A2", outcome=Outcome.SUCCEEDED, ended_at=T0 - 600)
    m1 = repo.enqueue_merge(c, "R1", "C00005", now=T0 - 500)
    repo.set_merge_status(c, m1, MergeStatus.MERGED, now=T0 - 400)
    repo.enqueue_merge(c, "R1", "C00003", now=T0 - 10)
    repo.add_stop(c, StopScope.ALL, now=T0 - 720)
    repo.add_stop(c, StopScope.CARD, "C00002", now=T0 - 60)
    repo.kv_set(c, PAUSE_KV_KEY, {"since": T0 - 90}, now=T0)
    repo.upsert_offerings(c, [OFF_CLAUDE, OFF_AGY], now=T0)
    repo.disable_offering(c, OFF_AGY.id, "유출 뒤 꺼짐", now=T0)
    repo.upsert_hosts(
        c,
        {"mac": {"kind": "mac", "enabled": True}, "docker_local": {"kind": "docker_local", "enabled": False}},
        now=T0,
    )
    repo.insert_policy_snapshot(c, "h" * 64, {"policy.toml": ""}, now=T0)
    repo.set_exhausted(c, "google:subscription", "weekly", T0 + 600, now=T0)
    c.close()
    return db_path


@pytest.fixture
def ro(full_db):
    c = open_db(full_db, readonly=True)
    yield c
    c.close()


def full_view(ro, **kw) -> TopView:
    args = dict(
        now=T0,
        places=[PlaceView("mac", "mac", 12 * 1024**3, "normal", ("메모리 여유 부족\x1b[2J",))],
        quota={"anthropic:subscription": QuotaView(42.0, T0 - 30)},
        unapplied_control=True,
        judge_waiting={"C00003": "다른 회사 판정자 없음"},
        agy_model_missing=True,
    )
    args.update(kw)
    return load_top_view(ro, **args)


# --------------------------------------------------------------------------- loading


def test_load_counts_and_lists(ro):
    v = full_view(ro)
    assert (v.merged, v.running, v.judging, v.merge_queue) == (1, 1, 1, 1)
    assert [(lim.limit_owner, lim.percent) for lim in v.limits] == [
        ("anthropic:subscription", 42.0),
        ("google:subscription", None),
    ]
    assert v.limits[1].exhausted_until == T0 + 600
    assert [p.host_id for p in v.places] == ["mac"]  # docker_local is disabled
    assert v.places[0].free_bytes == 12 * 1024**3
    [a] = v.attempts
    assert (a.attempt_id, a.card_id, a.card_state, a.offering_id, a.host_id) == (
        "A1",
        "C00002",
        "running",
        OFF_CLAUDE.id,
        "mac",
    )
    assert [(d.kind, d.target_id) for d in v.decisions] == [
        ("lineage_held", "L1"),
        ("card_held", "C00004"),  # C00001 is held through its lineage, listed once as L1
        ("judge_waiting", "C00003"),
    ]
    assert v.judge_waiting_known
    assert [(s.scope, s.target) for s in v.stops] == [("all", None), ("card", "C00002")]
    assert v.paused and v.paused_since == T0 - 90
    assert v.goals_needing_cards == ("G2",)
    assert [(o.offering_id, o.reason) for o in v.offerings_off] == [(OFF_AGY.id, "유출 뒤 꺼짐")]
    assert v.policy_applied and v.r2_runner_missing is True
    assert v.unapplied_control is True and v.agy_model_missing is True


def test_load_is_read_only(ro):
    full_view(ro)
    assert ro.total_changes == 0


def test_view_round_trips_as_json(ro):
    v = full_view(ro)
    d = json.loads(json.dumps(v.to_dict()))
    assert TopView.from_dict(d) == v


def test_empty_db(db_path):
    c = open_db(db_path, readonly=True)
    try:
        v = load_top_view(c, now=T0)
    finally:
        c.close()
    assert (v.merged, v.running, v.judging, v.merge_queue) == (0, 0, 0, 0)
    assert v.limits == () and v.places == () and v.decisions == ()
    assert v.r2_runner_missing is None and not v.policy_applied
    assert todo_items(v) == []
    out = strip(render_top(v, width=100))
    assert "한도 n/a" in out and "장소 n/a" in out and "교차 판정자 대기 n/a" in out
    assert "정지 없음" in out


# --------------------------------------------------------------------------- 지금 할 일


def test_todo_items_order_and_ops(ro):
    items = todo_items(full_view(ro))
    assert [i.number for i in items] == list(range(1, len(items) + 1))
    assert [(i.kind, i.target_id, i.op) for i in items] == [
        ("resume_all", None, "resume"),
        ("resume_card", "C00002", "resume"),
        ("unhold", "L1", "unhold"),
        ("unhold", "C00004", "unhold"),
        ("card_file", "G2", "card_add"),
        ("policy_apply", None, "policy_apply"),
        ("offering_enable", OFF_AGY.id, "offering_enable"),
        ("setup_r2", None, None),
        ("setup_agy_model", None, None),
    ]
    assert items[0].args == {"scope": "all"} and "일시정지" in items[0].label_ko
    assert items[1].args == {"scope": "card", "target": "C00002"}
    assert items[2].args == {"target": "L1"}
    assert items[4].args == {"goal_id": "G2"}
    assert "본인 확인" in items[0].label_ko and "본인 확인" in items[2].label_ko


def test_todo_pause_only():
    v = TopView(now=T0, merged=0, running=0, judging=0, merge_queue=0, paused=True, paused_since=T0 - 30)
    [item] = todo_items(v)
    assert (item.kind, item.op, item.args) == ("resume_pause", "resume", {"scope": "all"})
    assert "본인 확인" not in item.label_ko


def test_todo_labels_are_clean(ro):
    for item in todo_items(full_view(ro)):
        assert "\x1b" not in item.label_ko and "\n" not in item.label_ko and "‮" not in item.label_ko
        assert FAKE_TOKEN[:16] not in item.label_ko


# --------------------------------------------------------------------------- rendering


def test_render_top_contents(ro):
    out = strip(render_top(full_view(ro), width=200))
    assert "병합 1 · 진행 1 · 판정 대기 1 · 병합 대기열 1" in out
    assert "anthropic:subscription 42%" in out
    assert "google:subscription 소진 (10분 0초 뒤 풀림)" in out
    assert "장소 mac 여유 12.0GiB 압박 normal" in out
    assert "입장 막힘: 메모리 여유 부족" in out
    assert "전체 정지 중 (12분 0초째)" in out and "카드 C00002 정지 중" in out
    assert "큐 일시정지 중 (1분 30초째)" in out
    assert "A1 C00002 running build claude.claude_plan.default.high mac 2분 5초" in out
    assert "L1 3연속 보류" in out and "C00004 보류" in out and "C00003 교차 판정자 대기" in out
    assert "지금 할 일 (9)" in out and "1. 전체 정지와 큐 일시정지 중입니다" in out


def test_render_cleans_worker_text(ro):
    for color in (True, False):
        out = render_top(full_view(ro), width=300, color=color)
        plain = strip(out)
        assert "\x1b" not in plain  # only our own SGR codes, which strip() removed
        assert "]52" not in out and "[2J" not in out
        assert "‮" not in out
        assert FAKE_TOKEN[:16] not in out
        assert "<tag>" not in out
        if not color:
            assert "\x1b" not in out
    # One line per row: the newline inside the hold reason did not split the row.
    lines = strip(render_top(full_view(ro), width=300)).splitlines()
    assert any(line.startswith("  L1 3연속 보류: 3연속 실패 ") for line in lines)


def test_unknown_values_are_gray_na_never_green(ro):
    v = load_top_view(ro, now=T0)  # no places, quota or judge info from the manager
    out = render_top(v, width=200, color=True)
    plain = strip(out)
    assert "장소 mac 여유 n/a 압박 n/a" in plain
    assert "anthropic:subscription 한도 상태 모름" in plain
    assert "교차 판정자 대기 n/a" in plain
    assert re.search(r"\x1b\[32m[^\x1b]*(n/a|모름|오래됨)", out) is None
    for m in re.finditer(r"n/a", out):
        assert out[: m.start()].endswith("\x1b[90m")
    assert "\x1b[90m한도 상태 모름" in out


def test_unapplied_unknown_is_na(ro):
    v = load_top_view(ro, now=T0, unapplied_control=None)
    assert "제어 파일 반영 여부 n/a" in strip(render_top(v))
    assert "제어 파일 반영 여부: n/a" in render_status(v)


def test_stale_quota(ro):
    v = full_view(ro, quota={"anthropic:subscription": QuotaView(10.0, T0 - QUOTA_STALE_S - 1)})
    assert "anthropic:subscription 한도 상태 오래됨" in strip(render_top(v, width=200))


def test_quota_colors(ro):
    for pct, code in ((42.0, "\x1b[32m"), (85.0, "\x1b[33m"), (97.0, "\x1b[31m")):
        v = full_view(ro, quota={"anthropic:subscription": QuotaView(pct, T0)})
        assert f"{code}{pct:.0f}%" in render_top(v, width=200)


@pytest.mark.parametrize("w", [20, 40, 64])
def test_width_is_respected(ro, w):
    for line in strip(render_top(full_view(ro), width=w)).splitlines():
        assert width(line) <= w, line


def test_render_status_plain(ro):
    out = render_status(full_view(ro))
    assert "\x1b" not in out
    assert "병합 1, 진행 1, 판정 대기 1, 병합 대기열 1" in out
    assert "결정 필요: L1(3연속 보류), C00004(보류), C00003(교차 판정자 대기)" in out
    assert "정지: 전체 정지 중" in out
    assert FAKE_TOKEN[:16] not in out and "‮" not in out


def test_places_from_manager_without_host_row(ro):
    v = full_view(ro, places=[PlaceView("vm1", "docker_remote", None, "critical", ())])
    hosts = [p.host_id for p in v.places]
    assert hosts == ["mac", "vm1"]
    out = render_top(v, width=200)
    assert "\x1b[31mcritical" in out
    assert "장소 mac 여유 n/a 압박 n/a" in strip(out)
