"""orch.manager: failures, fallbacks and holds (DESIGN §4.3-4.4, §5, §6.4, §8.5, §10, §14 P1a)."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch.human.protocol import ErrorCode
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import FAIL_OUT, PASS_OUT, World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

DONE = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}
DONE_V2 = {"do": "done", "files": {"notes/CH1/a.txt": "work v2\n"}}


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def lineage_of(world: World, m, card_id: str):
    return store.get_lineage(m.conn, world.card(m, card_id).lineage_id)


def test_quota_on_first_offering_falls_back_to_the_second(world: World) -> None:
    m = world.start()
    reset = int(world.clock() + 10 * 86400)
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [{"do": "quota", "reset": reset}, DONE]})
    # agy did the work; the only other-model judge is Claude, spent: decision 3 waits (§8.4).
    world.drive(m, lambda: cid in m.judge_waiting, timeout=60)
    assert world.state(m, cid) is CardState.JUDGING
    assert "교차 판정자 대기" in m.judge_waiting[cid]
    view = world.ok(m, "top")["view"]
    assert any(d["kind"] == "judge_waiting" and d["target_id"] == cid for d in view["decisions"])
    assert store.exhausted_until(m.conn, "anthropic:subscription", now=world.clock()) is not None
    # Past the reset the Claude judge is available again and the card merges.
    world.clock.advance(11 * 86400)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60)
    atts = world.attempts(m, cid)
    assert [a.offering_id.split(".")[0] for a in atts] == ["claude", "agy"]
    assert atts[0].outcome is Outcome.QUOTA_EXHAUSTED and not atts[0].counts_as_failure
    assert world.attempts_by(cid, "claude") == 1 and world.attempts_by(cid, "agy") == 1
    assert lineage_of(world, m, cid).strikes == 0
    exhausted = world.events(m, "offering_exhausted")
    assert exhausted and exhausted[0]["subjects"]["limit_owner"] == "anthropic:subscription"


def test_timeout_kills_the_group_and_retries(world: World) -> None:
    m = world.start(attempt_timeout_s=2.0)
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [{"do": "sleep", "s": 60}, DONE]})
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    first = world.attempts(m, cid)[0]
    assert first.outcome in (Outcome.TASK_FAIL, Outcome.TIMEOUT_INFRA), first
    assert first.pgid and not _group_alive(first.pgid)
    assert len(world.attempts(m, cid)) == 2


def _group_alive(pgid: int) -> bool:
    from orch import proc

    return bool(proc.live_pgids([pgid]))


def test_three_counted_failures_hold_the_lineage_until_unhold(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": ["nochange", "nochange", "nochange", DONE]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    world.settle(m)
    atts = world.attempts(m, cid)
    assert len(atts) == 3 and all(a.counts_as_failure and a.outcome is Outcome.TASK_FAIL for a in atts)
    lin = lineage_of(world, m, cid)
    assert lin.held and lin.strikes == 3
    assert world.card(m, cid).hold_reason.startswith("3연속 실패")
    held = [e for e in world.events(m, "held") if e["level"] == "high"]
    assert held and held[0]["subjects"]["card"] == cid
    # Nothing more runs while held.
    for _ in range(5):
        m.tick()
        world.clock.advance(31)
    assert len(world.attempts(m, cid)) == 3

    denied = world.op(m, "unhold", {"target": lin.id})
    assert not denied.ok and denied.error.code == ErrorCode.IDENTITY_REQUIRED.value
    res = world.ok(m, "unhold", {"target": lin.id}, verified=True)
    assert res["cards"] == [cid]
    assert lineage_of(world, m, cid).strikes == 0 and not lineage_of(world, m, cid).held
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60)
    assert len(world.attempts(m, cid)) == 4


def test_blocked_worker_holds_the_card_without_a_strike(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": ["blocked"]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    (att,) = world.attempts(m, cid)
    assert att.outcome is Outcome.SUCCEEDED and not att.counts_as_failure
    assert world.card(m, cid).hold_reason == "blocked: missing_env"
    lin = lineage_of(world, m, cid)
    assert lin.strikes == 0 and not lin.held


def test_judge_fail_is_a_strike_and_the_card_runs_again(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [DONE, DONE_V2]})
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60)
    rows = m.conn.execute("SELECT verdict FROM verdicts WHERE card_id = ? ORDER BY rowid", (cid,))
    assert [r[0] for r in rows] == ["FAIL", "PASS"]
    assert len(world.attempts(m, cid)) == 2
    assert world.main_files(m)["notes/CH1/a.txt"] == "work v2\n"
    assert lineage_of(world, m, cid).strikes == 0  # reset by the merge


def test_the_same_change_after_a_fail_never_merges_and_ends_held(world: World) -> None:
    """§8.5: a FAIL is pinned to its patch-id; a later PASS on the same change does not merge it."""
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [DONE]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    assert "FAIL" in world.card(m, cid).hold_reason
    assert lineage_of(world, m, cid).held
    assert "notes/CH1/a.txt" not in world.main_files(m)


def test_leaked_credential_excludes_the_result_and_turns_the_offering_off(world: World) -> None:
    m = world.start()
    token = world.creds.read("x")
    leak = {"do": "done", "files": {"notes/CH1/a.txt": f"token {token}\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [leak, DONE]})
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    first, second = world.attempts(m, cid)
    assert first.offering_id.startswith("claude.") and not first.counts_as_failure
    assert second.offering_id.startswith("agy.")
    leaks = world.events(m, "leak_detected")
    assert leaks and leaks[0]["level"] == "high" and leaks[0]["payload"]["registered"] is True
    st = store.get_offering(m.conn, first.offering_id)
    assert st.disabled
    assert token not in world.main_files(m)["notes/CH1/a.txt"]
    # Turning it back on needs the person's identity (§0 H).
    denied = world.op(m, "offering_enable", {"offering_id": first.offering_id})
    assert not denied.ok and denied.error.code == ErrorCode.IDENTITY_REQUIRED.value
    world.ok(m, "offering_enable", {"offering_id": first.offering_id}, verified=True)
    assert not store.get_offering(m.conn, first.offering_id).disabled
