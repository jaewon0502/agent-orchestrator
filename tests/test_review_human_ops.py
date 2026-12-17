"""Review fixes in orch.manager.ops (cluster "human"): R16/R92 sticky leak disable,
R51/R62 resume scope all, R104 unhold of an overlapping held lineage, R63 goal add by
repo id, R42/R70/R75 repo import off the main thread."""

from __future__ import annotations

import json
import threading
import time
from pathlib import Path

import pytest

from orch import events
from orch.classify import Classification
from orch.gitops import Canonical, Git
from orch.human.protocol import ErrorCode
from orch.manager import ops as ops_mod
from orch.manager.schedule import LEAK_DISABLED_REASON
from orch.model import CardState, GoalState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import World, chore, e2e, notes_e2e_test
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

DONE = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _denied(resp) -> bool:
    return not resp.ok and resp.error.code == ErrorCode.IDENTITY_REQUIRED.value


# --------------------------------------------------------------------------- R16 / R92


def _leak_off(m, oid: str) -> None:
    """The same writes as ScheduleMixin._on_leak for a registered credential."""
    with m.conn:
        store.disable_offering(m.conn, oid, LEAK_DISABLED_REASON, now=m.now())
        m.emit(
            events.Kind.OFFERING_DISABLED,
            events.Level.HIGH,
            subjects={"offering": oid},
            payload={"reason": LEAK_DISABLED_REASON},
        )


def _claude(m):
    return next(o.offering for o in store.list_offerings(m.conn) if o.offering.id.startswith("claude."))


def test_real_leak_stays_identity_gated_after_the_reason_is_overwritten(world: World) -> None:
    m = world.start()
    token = world.creds.read("x")
    leak = {"do": "done", "files": {"notes/CH1/a.txt": f"token {token}\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [leak, DONE]})
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    oid = world.attempts(m, cid)[0].offering_id
    assert store.get_offering(m.conn, oid).disabled_reason == LEAK_DISABLED_REASON
    # A person's (or proxy's) offering_disable keeps the leak reason.
    world.ok(m, "offering_disable", {"offering_id": oid, "reason": "x"})
    assert store.get_offering(m.conn, oid).disabled_reason == LEAK_DISABLED_REASON
    assert _denied(world.op(m, "offering_enable", {"offering_id": oid}))
    # The router overwrites the reason (auth_invalid on another attempt of the offering).
    off = next(o.offering for o in store.list_offerings(m.conn) if o.offering.id == oid)
    with m.conn:
        m.apply_router_actions(
            off, Classification(outcome=Outcome.AUTH_INVALID, reason="x", counts_as_failure=False), "1.0"
        )
    assert store.get_offering(m.conn, oid).disabled_reason != LEAK_DISABLED_REASON
    assert _denied(world.op(m, "offering_enable", {"offering_id": oid}))
    assert store.get_offering(m.conn, oid).disabled
    world.ok(m, "offering_enable", {"offering_id": oid}, verified=True)
    assert not store.get_offering(m.conn, oid).disabled


def test_cred_add_does_not_turn_a_leaked_offering_back_on(world: World) -> None:
    m = world.start()
    world.apply(m)
    oid = _claude(m).id
    _leak_off(m, oid)
    # The setup-failure path (schedule.py) writes this reason over the leak one.
    with m.conn:
        store.disable_offering(m.conn, oid, ops_mod.CRED_READ_FAILED, now=m.now())
    res = world.ok(m, "cred_add", {"kind": "claude-setup-token"})
    assert oid not in res["enabled"] and store.get_offering(m.conn, oid).disabled
    assert _denied(world.op(m, "offering_enable", {"offering_id": oid}))


def test_sticky_leak_ends_with_a_verified_enable(world: World) -> None:
    m = world.start()
    world.apply(m)
    oid = _claude(m).id
    _leak_off(m, oid)
    world.ok(m, "offering_enable", {"offering_id": oid}, verified=True)
    # A later, unrelated disable is an ordinary one again.
    world.ok(m, "offering_disable", {"offering_id": oid, "reason": "잠깐 끔"})
    world.ok(m, "offering_enable", {"offering_id": oid})
    assert not store.get_offering(m.conn, oid).disabled
    # An offering that never leaked: no identity, and cred_add still turns it on.
    with m.conn:
        store.disable_offering(m.conn, oid, ops_mod.CRED_READ_FAILED, now=m.now())
    assert oid in world.ok(m, "cred_add", {"kind": "claude-setup-token"})["enabled"]


# --------------------------------------------------------------------------- R51 / R62


def _stopped_cards(world: World, m, n: int = 2) -> list[str]:
    gid = world.goal(m)
    cards = [chore(f"S{i}") for i in range(1, n + 1)]
    cids = world.add_cards(m, gid, [*cards, e2e(notes_e2e_test(*(c["slug"] for c in cards)))])[:n]
    for cid in cids:
        store.set_card_state(m.conn, cid, CardState.STOPPED, now=m.now())
    return cids


def test_unpause_keeps_partial_stops_and_needs_no_identity(world: World) -> None:
    m = world.start()  # no policy: nothing is scheduled
    c1, _c2 = _stopped_cards(world, m)
    world.ok(m, "stop", {"scope": "card", "target": c1})
    world.ok(m, "stop", {"scope": "vendor", "target": "google"})
    world.ok(m, "pause")
    res = world.ok(m, "resume")  # the pause item / `p` / '재개'
    assert res["lifted"] == 0 and res["kept"] == 2
    assert not m.paused()
    assert {(s.scope.value, s.target) for s in m.stops()} == {("card", c1), ("vendor", "google")}
    assert world.state(m, c1) is CardState.STOPPED


def test_resume_all_lifts_the_full_stop_but_not_a_card_stop(world: World) -> None:
    m = world.start()
    c1, c2 = _stopped_cards(world, m)
    world.ok(m, "stop", {"scope": "card", "target": c1})
    world.ok(m, "stop")
    assert _denied(world.op(m, "resume"))
    res = world.ok(m, "resume", verified=True)
    assert res["lifted"] == 1 and res["cards"] == 1 and res["kept"] == 1
    assert [(s.scope.value, s.target) for s in m.stops()] == [("card", c1)]
    assert world.state(m, c1) is CardState.STOPPED and world.state(m, c2) is CardState.WAITING
    # The card stop is lifted through its own target.
    world.ok(m, "resume", {"scope": "card", "target": c1}, verified=True)
    assert world.state(m, c1) is CardState.WAITING and not m.stops()


# --------------------------------------------------------------------------- R104


def _overlap_card(world: World, m) -> tuple[str, str, str]:
    g1 = world.goal(m, "first")
    ids1 = world.add_cards(m, g1, [chore("A"), chore("B"), e2e(notes_e2e_test("A", "B"))])
    la, lb = (world.card(m, c).lineage_id for c in ids1[:2])
    return g1, la, lb


def _add_x(world: World, m) -> str:
    g2 = world.goal(m, "second")
    cards = [chore("X", paths=("notes/**",)), e2e(notes_e2e_test("X"), where="tests/e2e2")]
    res = world.ok(m, "card_add", {"goal_id": g2, "cards_json": json.dumps(cards, ensure_ascii=False)})
    return res["card_ids"][0]


def test_unholding_the_overlapped_lineage_releases_the_card(world: World) -> None:
    m = world.start()
    _, la, lb = _overlap_card(world, m)
    store.hold_lineage(m.conn, lb, "3연속 실패")
    x = _add_x(world, m)
    cx = world.card(m, x)
    assert cx.lineage_id == la and cx.state is CardState.HELD and lb in cx.hold_reason
    res = world.ok(m, "unhold", {"target": lb}, verified=True)
    assert x in res["cards"] and world.state(m, x) is CardState.WAITING


def test_card_stays_held_while_another_overlapped_lineage_is_held(world: World) -> None:
    m = world.start()
    _, la, lb = _overlap_card(world, m)
    store.hold_lineage(m.conn, la, "3연속 실패")
    store.hold_lineage(m.conn, lb, "3연속 실패")
    x = _add_x(world, m)
    assert world.card(m, x).lineage_id == la and world.state(m, x) is CardState.HELD
    assert x not in world.ok(m, "unhold", {"target": lb}, verified=True)["cards"]
    assert world.state(m, x) is CardState.HELD
    assert x in world.ok(m, "unhold", {"target": la}, verified=True)["cards"]
    assert world.state(m, x) is CardState.WAITING


# --------------------------------------------------------------------------- R63


def test_goal_add_by_repo_id(world: World) -> None:
    m = world.start()
    first = world.ok(m, "goal_add", {"repo": str(world.source), "prompt": "하나"})
    again = world.ok(m, "goal_add", {"repo": first["repo_id"], "prompt": "둘"})
    assert again["repo_id"] == first["repo_id"] and again["goal_id"] != first["goal_id"]
    if again.get("pending"):
        # The import outlasted IMPORT_WAIT_S (a loaded machine): the goal row is written when
        # it ends. The manager clock does not move while it runs.
        world.drive(m, lambda: store.get_goal(m.conn, again["goal_id"]) is not None, timeout=30, step=0.0)
    assert store.get_goal(m.conn, again["goal_id"]).repo_id == first["repo_id"]
    missing = world.op(m, "goal_add", {"repo": "R99", "prompt": "셋"})
    assert not missing.ok and missing.error.code == ErrorCode.NOT_FOUND.value


# --------------------------------------------------------------------------- R42 / R70 / R75


def test_registered_repo_goal_add_runs_no_git(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    m = world.start()
    world.goal(m, "하나")

    def no_git(*a, **kw):
        raise AssertionError("git on the command thread")

    monkeypatch.setattr(Canonical, "sync_source", no_git)
    monkeypatch.setattr(Git, "ensure_canonical", no_git)
    gid = world.goal(m, "둘")
    assert store.get_goal(m.conn, gid).state is GoalState.NEEDS_CARDS


def _slow_import(monkeypatch: pytest.MonkeyPatch, *, fail: bool = False) -> threading.Event:
    monkeypatch.setattr(ops_mod, "IMPORT_WAIT_S", 0.2)
    gate = threading.Event()
    orig = Git.ensure_canonical

    def slow(self, *a, **kw):
        assert gate.wait(30)
        if fail:
            raise ValueError("no main")
        return orig(self, *a, **kw)

    monkeypatch.setattr(Git, "ensure_canonical", slow)
    return gate


def test_slow_import_answers_pending_and_writes_each_goal_once(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    m = world.start()
    gate = _slow_import(monkeypatch)
    t0 = time.monotonic()
    first = world.ok(m, "goal_add", {"repo": str(world.source), "prompt": "하나"})
    assert time.monotonic() - t0 < 3.0  # well inside the ~5 s answer budget
    assert first["pending"] is True and first["goal_id"] == "G1"
    # The main loop is free meanwhile, and the pending goal is not usable yet.
    m.tick()
    for op, args in (("goal_show", {"goal_id": "G1"}), ("card_add", {"goal_id": "G1", "cards_json": "[]"})):
        resp = world.op(m, op, args)
        assert (
            not resp.ok
            and resp.error.code == ErrorCode.CONFLICT.value
            and "가져오는 중" in resp.error.message_ko
        )
    # A second goal on the same folder (or the reserved repo id) joins the same import.
    second = world.ok(m, "goal_add", {"repo": first["repo_id"], "prompt": "둘"})
    assert second["pending"] is True and second["repo_id"] == first["repo_id"]
    assert store.list_goals(m.conn) == []
    gate.set()
    world.drive(m, lambda: len(store.list_goals(m.conn)) == 2, timeout=30)
    goals = store.list_goals(m.conn)
    assert sorted(g.id for g in goals) == ["G1", "G2"] and {g.repo_id for g in goals} == {first["repo_id"]}
    assert store.kv_get(m.conn, f"repo:{first['repo_id']}:integrity")
    assert world.ok(m, "goal_show", {"goal_id": "G1"})["goal"]["state"] == GoalState.NEEDS_CARDS.value
    for _ in range(3):
        m.tick()
    assert len(store.list_goals(m.conn)) == 2


def test_failed_pending_import_is_reported(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    m = world.start()
    gate = _slow_import(monkeypatch, fail=True)
    res = world.ok(m, "goal_add", {"repo": str(world.source), "prompt": "하나"})
    assert res["pending"] is True
    gate.set()
    world.drive(m, lambda: bool(world.events(m, "goal_state")), timeout=30)
    ev = world.events(m, "goal_state")[0]
    assert ev["level"] == "warn" and ev["subjects"]["goal"] == res["goal_id"]
    resp = world.op(m, "goal_show", {"goal_id": res["goal_id"]})
    assert (
        not resp.ok
        and resp.error.code == ErrorCode.NOT_FOUND.value
        and "등록하지 못했습니다" in resp.error.message_ko
    )
    assert store.get_repo(m.conn, res["repo_id"]) is None
    assert not world.paths.canonical_repo(res["repo_id"]).exists()
