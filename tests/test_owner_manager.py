"""Owner decisions 2026-12-06 in the manager (cluster "manager").

Decision 3: orch's pinned CLI copies are followed after the free checks, with probation
and rollback. Decision 5: the agy login check, the 180 s heartbeat limit, infra holds
after 5 with backoff on both paths, and caffeinate only while a card moves without the
person. Decision 4: the manager's commits carry the stored commit identity. Decision 2:
refused human requests are recorded.

Fakes only: the World's fake CLIs, fake pins, a fake login check, a fake caffeinate.
No real claude, agy, caffeinate, keychain or network.
"""

from __future__ import annotations

import dataclasses
import json
import subprocess
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from orch import cliver, events
from orch.adapters import agy as agy_mod
from orch.classify import Classification
from orch.gitops import CommitIdentity
from orch.human import render
from orch.human.server import Refusal
from orch.manager import __main__ as main_mod
from orch.manager import core as core_mod
from orch.manager import merging, schedule, watch
from orch.manager.core import AgyLoginResult
from orch.model import CardState, GoalState
from orch.peercheck import PeerLevel
from orch.router import disable_reason_ko
from orch.store import repo as store
from orch.types import Outcome, Problem
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

FIXTURES = Path(__file__).parent / "fixtures"
SLEEP = {"do": "sleep", "s": 60}


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def about(world: World, m: Any, kind: events.Kind, what: str) -> list[dict[str, Any]]:
    return [e for e in world.events(m, kind.value) if e["payload"].get("about") == what]


def todo(world: World, m: Any) -> list[render.TodoItem]:
    return render.todo_items(render.TopView.from_dict(world.ok(m, "top")["view"]))


def offerings_of(m: Any, harness: str) -> list[Any]:
    return [st for st in store.list_offerings(m.conn) if st.offering.harness == harness]


# ---------------------------------------------------------------- constants (decision 5)


def test_heartbeat_limit_and_infra_holds_follow_the_owner_values() -> None:
    assert watch.STALE_S == 180.0
    assert schedule.INFRA_HOLD_AFTER == 5
    assert merging.MERGE_INFRA_HOLD_AFTER == 5


def test_infra_backoff_doubles_and_is_shared_by_both_paths(world: World) -> None:
    m = world.start()
    t0 = m.now()
    waits = [m.infra_backoff(f"C{n}", n) - t0 for n in range(1, 5)]
    assert waits == [30.0, 60.0, 120.0, 240.0]
    assert m.backoff_left("C1", t0 + 10) == 20.0
    assert m.backoff_left("C1", t0 + 40) == 0.0
    assert m.backoff_left("nope", t0) == 0.0


def test_a_failed_merge_waits_a_backoff_and_holds_after_five(world: World, monkeypatch) -> None:
    """The merge path's manager-side failures: back to QUEUED with the attempt path's
    backoff (the cards behind go on), held after MERGE_INFRA_HOLD_AFTER in a row."""
    tries: list[float] = []

    def broken(*a: Any, **kw: Any) -> Any:
        tries.append(world.clock())
        raise OSError("disk went away")

    monkeypatch.setattr(merging.mergeq, "build_candidate", broken)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: len(tries) == 1 and m.idle(), timeout=90, step=0.0)
    m.tick()
    assert world.state(m, cid) is CardState.QUEUED
    assert m.backoff_left(cid, m.now()) == 30.0
    m.tick()
    assert "병합을 다시 하기 전에 기다립니다" in m.waiting_reason[cid]
    assert len(tries) == 1  # no new try inside the backoff
    world.drive(m, lambda: world.card(m, cid).hold_reason is not None, timeout=120, step=10.0)
    assert len(tries) == merging.MERGE_INFRA_HOLD_AFTER == 5
    gaps = [round(b - a) for a, b in zip(tries, tries[1:], strict=False)]
    assert all(g >= w for g, w in zip(gaps, (30, 60, 120, 240), strict=True)), gaps
    assert "인프라 반복 실패" in world.card(m, cid).hold_reason


# ---------------------------------------------------------------- pinned CLIs (decision 3)


class FakePins:
    """``core.CliPins``: follow-up answers queued by the test; probation recorded."""

    def __init__(self, *rounds: list[cliver.FollowUp]) -> None:
        self.rounds = list(rounds)
        self.follow_calls = 0
        self.notes: list[tuple[str, str, bool]] = []
        self.reasons: list[str] = []
        self.kws: list[dict[str, Any]] = []
        self.rollback: cliver.Rollback | None = None

    def follow_up(self) -> list[cliver.FollowUp]:
        self.follow_calls += 1
        return self.rounds.pop(0) if self.rounds else []

    def note_attempt(
        self, harness: str, exe: str, *, drift: bool, reason: str = "harness_drift", **kw: Any
    ) -> cliver.Rollback | None:
        self.notes.append((harness, exe, drift))
        self.reasons.append(reason)
        self.kws.append(kw)
        rb, self.rollback = self.rollback, None
        return rb


def refused(to: str = "2.1.400") -> cliver.FollowUp:
    return cliver.FollowUp(
        harness="claude",
        action="refused",
        from_version="2.1.336",
        to_version=to,
        problems=(Problem(code="required_flag_missing", detail="--safe-mode"),),
        message_ko=f"claude {to}: 무료 점검에서 받지 않음",
    )


def promoted(to: str = "2.1.401") -> cliver.FollowUp:
    return cliver.FollowUp(
        harness="claude",
        action="promoted",
        from_version="2.1.336",
        to_version=to,
        how=cliver.HOW_AUTO,
        message_ko=f"claude {to}를 따라감",
    )


def test_follow_up_at_start_and_every_6_h_shows_a_refusal_until_followed(world: World) -> None:
    pins = FakePins([refused()], [promoted()])
    m = world.start(cli=pins)
    world.settle(m)
    assert pins.follow_calls == 1  # at start (first tick), off the main thread
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_version")
    assert ev["level"] == "warn" and ev["payload"]["action"] == "refused"
    assert ev["payload"]["to_version"] == "2.1.400"
    rec = store.kv_get(m.conn, render.CLI_REFUSED_KV)["claude"]
    assert (rec["version"], rec["current"]) == ("2.1.400", "2.1.336")
    assert "required_flag_missing" in rec["reason"]
    (item,) = [t for t in todo(world, m) if t.kind == "cli_refused"]
    assert item.op is None and "2.1.400" in item.label_ko and "2.1.336" in item.label_ko

    world.clock.advance(core_mod.CLI_FOLLOW_EVERY_S - 60)
    world.settle(m)
    assert pins.follow_calls == 1  # not due yet
    world.clock.advance(120)
    world.settle(m)
    assert pins.follow_calls == 2
    evs = about(world, m, core_mod.KIND_CLI_VERSION, "cli_version")
    assert [e["payload"]["action"] for e in evs] == ["refused", "promoted"]
    assert evs[-1]["level"] == "info"
    assert store.kv_get(m.conn, render.CLI_REFUSED_KV) == {}
    assert not [t for t in todo(world, m) if t.kind == "cli_refused"]


def test_a_first_pin_turns_on_the_offerings_turned_off_for_want_of_the_cli(world: World) -> None:
    """I2 (c): with nothing pinned, the CLI's offerings went off ('CLI를 쓸 수 없어 껐습니다');
    the person installs a tested version and the follow-up pins it: they come back on. One
    the person turned off and a leaked one stay off."""
    first = cliver.FollowUp(
        harness="claude",
        action="promoted",
        from_version=None,
        to_version="2.1.337",
        how=cliver.HOW_CODE_RANGE,
        message_ko="claude 없음 → 2.1.337: 시험한 범위 안이라 따라감",
    )
    pins = FakePins([], [first])
    m = world.start(cli=pins)
    world.apply(m)
    world.settle(m)
    claude = [st.offering.id for st in offerings_of(m, "claude")]
    assert len(claude) >= 3
    off, person, leaked = claude[0], claude[1], claude[2]
    with m.conn:
        for oid in (off, leaked):
            store.disable_offering(
                m.conn, oid, schedule.harness_off_reason("version_out_of_range"), now=m.now()
            )
        store.disable_offering(m.conn, person, "사람이 끔", now=m.now())
        m.emit(
            events.Kind.OFFERING_DISABLED,
            events.Level.HIGH,
            subjects={"offering": leaked},
            payload={"reason": schedule.LEAK_DISABLED_REASON},
        )
    world.clock.advance(core_mod.CLI_FOLLOW_EVERY_S + 1)
    world.settle(m)
    assert pins.follow_calls == 2
    assert not store.get_offering(m.conn, off).disabled
    assert store.get_offering(m.conn, person).disabled and store.get_offering(m.conn, leaked).disabled
    ev = about(world, m, core_mod.KIND_CLI_VERSION, "cli_version")[-1]
    assert ev["payload"]["action"] == "promoted" and ev["payload"]["offerings"] == [off]


def test_a_refusal_says_why_in_korean_even_when_the_version_cannot_be_read(world: World) -> None:
    """Each PATH file is refused once (orch.cliver), so the person is asked then, also for
    a file whose version could not be read; the label puts no particle after a version."""
    removed = cliver.FollowUp(
        harness="claude",
        action="refused",
        from_version="2.1.336",
        to_version="2.1.402",
        problems=(Problem(code="missing_flags", detail="removed since 2.1.336: --safe-mode"),),
        message_ko="claude 새 버전 2.1.402: 무료 점검 실패",
    )
    unreadable = cliver.FollowUp(
        harness="agy",
        action="refused",
        from_version="1.6.0",
        to_version=None,
        problems=(Problem(code="version_unparsable", detail="agy dev build"),),
        message_ko="agy: 새 실행 파일의 버전을 읽지 못함. 지금 버전 그대로 씀",
    )
    m = world.start(cli=FakePins([removed, unreadable]))
    world.settle(m)
    labels = {t.target_id: t.label_ko for t in todo(world, m) if t.kind == "cli_refused"}
    assert labels == {
        "agy": (
            "agy 버전을 읽지 못한 새 실행 파일은 쓰지 않습니다: 버전을 읽지 못함. "
            "지금 1.6.0 버전을 계속 씁니다"
        ),
        "claude": (
            "claude 새 2.1.402 버전은 쓰지 않습니다: 2.1.336에 있던 플래그가 없음: --safe-mode. "
            "지금 2.1.336 버전을 계속 씁니다"
        ),
    }
    evs = about(world, m, core_mod.KIND_CLI_VERSION, "cli_version")
    assert sorted(e["payload"]["harness"] for e in evs) == ["agy", "claude"]


def test_each_finished_attempt_counts_for_probation_and_a_rollback_is_applied(world: World) -> None:
    pins = FakePins()
    m = world.start(cli=pins)
    pins.rollback = cliver.Rollback(
        harness="claude",
        rolled_back=True,
        from_version="2.1.401",
        to_version="2.1.336",
        exe="/store/claude/2.1.336/claude",
        reason="probation: harness_drift",
        message_ko="claude 2.1.401을 되돌림",
    )
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) not in (CardState.READY, CardState.RUNNING), timeout=60)
    world.settle(m)
    claude_runs = [n for n in pins.notes if n[0] == "claude"]
    assert claude_runs and claude_runs[0] == ("claude", str(world.bin / "claude"), False)
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert ev["level"] == "warn" and ev["payload"]["to_version"] == "2.1.336"


def test_a_stopped_or_unlaunched_run_says_nothing_about_the_cli(world: World) -> None:
    pins = FakePins()
    m = world.start(cli=pins)
    assert m.note_cli_run("claude", "/x", launched=False, stopped=False, drift=True) is None
    assert m.note_cli_run("claude", "/x", launched=True, stopped=True, drift=True) is None
    assert pins.notes == []
    m.note_cli_run("claude", "/x", launched=True, stopped=False, drift=True)
    assert pins.notes == [("claude", "/x", True)]
    m.cli = None  # no pins: nothing to count
    assert m.note_cli_run("claude", "/x", launched=True, stopped=False, drift=True) is None


DRIFT = Classification(outcome=Outcome.HARNESS_DRIFT, reason="flag drift", counts_as_failure=False)


def drift_run(m: Any, harness: str, run_id: str, *, version: str = "2.1.401") -> None:
    """One run of ``harness`` that ended in harness_drift, through the router."""
    with m.conn:
        m.apply_router_actions(offerings_of(m, harness)[0].offering, DRIFT, version, run_id=run_id)


def claude_rollback() -> cliver.Rollback:
    return cliver.Rollback(
        harness="claude",
        rolled_back=True,
        from_version="2.1.401",
        to_version="2.1.336",
        exe="/store/claude/2.1.336/claude",
        reason="probation: harness_drift",
    )


def test_rollback_turns_back_on_what_the_drift_turned_off_but_not_a_leaked_one(world: World) -> None:
    m = world.start()
    world.apply(m)
    drift = disable_reason_ko(Outcome.HARNESS_DRIFT)
    assert drift
    claude = [st.offering.id for st in offerings_of(m, "claude")]
    agy = offerings_of(m, "agy")[0].offering.id
    leaked, rest = claude[0], claude[1:]
    assert rest
    with m.conn:
        store.disable_offering(m.conn, leaked, schedule.LEAK_DISABLED_REASON, now=m.now())
        m.emit(
            events.Kind.OFFERING_DISABLED,
            events.Level.HIGH,
            subjects={"offering": leaked},
            payload={"reason": schedule.LEAK_DISABLED_REASON},
        )
        store.disable_offering(m.conn, agy, drift, now=m.now())  # another harness
    drift_run(m, "claude", "A1")  # the drift overwrites the reason; the leak stays sticky
    assert all(store.get_offering(m.conn, oid).disabled for oid in claude)
    m.on_cli_rollback(claude_rollback(), run_id="A1")
    assert not any(store.get_offering(m.conn, oid).disabled for oid in rest)
    assert store.get_offering(m.conn, leaked).disabled
    assert store.get_offering(m.conn, agy).disabled
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert sorted(ev["payload"]["offerings"]) == sorted(rest)

    # Nothing left to roll back to: everything stays off and the event is HIGH.
    m.on_cli_rollback(
        cliver.Rollback(
            harness="agy", rolled_back=False, from_version="1.6.0", to_version=None, exe=None, reason="x"
        )
    )
    assert store.get_offering(m.conn, agy).disabled
    assert about(world, m, core_mod.KIND_CLI_VERSION, "cli_rollback")[-1]["level"] == "high"


def test_rollback_leaves_off_what_an_earlier_drift_or_the_person_turned_off(world: World) -> None:
    """SEC-CLIVER-1: Y stays off from an earlier drift on the version that is current again,
    Z was turned off by the person; only what the probation run's drift turned off (X)
    comes back on."""
    m = world.start()
    world.apply(m)
    claude = [st.offering.id for st in offerings_of(m, "claude")]
    x, y = claude[0], claude[1]
    others = claude[2:]
    drift_run(m, "claude", "A0", version="2.1.336")  # t0: every claude offering off
    assert all(store.get_offering(m.conn, oid).disabled for oid in claude)
    for oid in (x, *others):  # t1: the person turns X (and any others) back on, leaves Y off
        world.ok(m, "offering_enable", {"offering_id": oid}, verified=True)
    if others:
        world.ok(m, "offering_disable", {"offering_id": others[0]})  # Z: the person's own stop
    drift_run(m, "claude", "A1")  # t2: the probation version drifts
    m.on_cli_rollback(claude_rollback(), run_id="A1")
    assert not store.get_offering(m.conn, x).disabled
    assert store.get_offering(m.conn, y).disabled
    if others:
        assert store.get_offering(m.conn, others[0]).disabled
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert x in ev["payload"]["offerings"] and y not in ev["payload"]["offerings"]


def test_rollback_turns_back_on_what_drifts_of_that_version_turned_off(world: World) -> None:
    """runtime-3: two runs of the rejected version drift at once; whichever run the rollback
    names, what both drifts turned off comes back on. A drift of another version, or a
    rollback naming no run of that version, turns nothing on."""
    m = world.start()
    world.apply(m)
    drift_run(m, "claude", "A1")  # turns every claude offering off
    drift_run(m, "claude", "A2")  # the same version: nothing left to turn off
    assert all(st.disabled for st in offerings_of(m, "claude"))
    m.on_cli_rollback(claude_rollback(), run_id="A2")
    assert not any(st.disabled for st in offerings_of(m, "claude"))
    assert m.drift_off == {}
    drift_run(m, "claude", "A3", version="2.1.336")
    m.on_cli_rollback(claude_rollback(), run_id="judge:A9")  # rolls back 2.1.401, not 2.1.336
    assert all(st.disabled for st in offerings_of(m, "claude"))
    assert set(m.drift_off["claude"]) == {"A3"}


def test_a_late_drift_of_a_version_no_longer_launched_turns_its_offerings_back_on(world: World) -> None:
    """runtime-3 (b): a run of the rolled-back version drifts after the rollback was applied
    (``Rollback.again``): what it turned off comes back on, with no second event."""
    m = world.start()
    world.apply(m)
    drift_run(m, "claude", "A1")
    m.on_cli_rollback(claude_rollback(), run_id="A1")
    drift_run(m, "claude", "A2", version="")  # no init event: version unknown
    assert all(st.disabled for st in offerings_of(m, "claude"))
    again = cliver.Rollback(
        harness="claude",
        rolled_back=False,
        from_version="2.1.401",
        to_version="2.1.336",
        exe="/store/claude/2.1.336/claude",
        reason="again",
        again=True,
    )
    m.on_cli_rollback(again, run_id="A2")
    assert not any(st.disabled for st in offerings_of(m, "claude"))
    assert len(about(world, m, core_mod.KIND_CLI_VERSION, "cli_rollback")) == 1


def test_a_newer_version_followed_turns_back_on_what_the_cli_turned_off(world: World) -> None:
    """runtime-7: offerings off because of a drift, or because no copy could be pinned, come
    back on with any version followed, not only the first one. The person's own stop and a
    leak stay."""
    pins = FakePins()
    m = world.start(cli=pins)
    world.apply(m)
    claude = [st.offering.id for st in offerings_of(m, "claude")]
    drift_run(m, "claude", "A1", version="2.1.336")
    with m.conn:
        store.disable_offering(m.conn, claude[0], schedule.harness_off_reason("exe_missing"), now=m.now())
    if len(claude) > 2:
        world.ok(m, "offering_enable", {"offering_id": claude[2]}, verified=True)
        world.ok(m, "offering_disable", {"offering_id": claude[2]})
    pins.rounds = [[promoted()]]
    world.clock.advance(core_mod.CLI_FOLLOW_EVERY_S + 1)
    world.settle(m)
    off = {st.offering.id for st in offerings_of(m, "claude") if st.disabled}
    assert off == ({claude[2]} if len(claude) > 2 else set())
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_version")
    assert set(ev["payload"]["offerings"]) == set(claude) - off
    assert m.drift_off == {}


def test_a_cli_stopped_with_nothing_to_go_back_to_comes_back_when_the_owner_accepts(world: World) -> None:
    """A drift with nothing to roll back to: the offerings stay off and a '지금 할 일' item
    asks for an update or ``orch-p0 cli accept``. Accepting that very version pins it again
    (another ``promoted_at``): the next follow-up turns them back on."""
    pins = FakePins()
    m = world.start(cli=pins)
    world.apply(m)
    drift_run(m, "claude", "A1", version="2.1.336")
    stopped = cliver.Rollback(
        harness="claude",
        rolled_back=False,
        from_version="2.1.336",
        to_version=None,
        exe=None,
        reason="harness_drift",
        message_ko="claude 2.1.336: 멈춤",
        pinned_at="2026-12-01T00:00:00Z",
    )
    m.on_cli_rollback(stopped, run_id="A1")
    world.settle(m)
    (item,) = [t for t in todo(world, m) if t.kind == "cli_stopped"]
    assert "되돌아갈 버전이 없어" in item.label_ko
    assert all(st.disabled for st in offerings_of(m, "claude"))
    assert not any(st.disabled for st in offerings_of(m, "agy"))
    same = cliver.FollowUp(
        harness="claude", action="none", current="2.1.336", current_at="2026-12-01T00:00:00Z"
    )
    pins.rounds = [[same]]
    world.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)  # looked at more often while stopped
    world.settle(m)
    assert pins.follow_calls >= 2 and [t for t in todo(world, m) if t.kind == "cli_stopped"]
    accepted = dataclasses.replace(same, current_at="2026-12-08T00:00:00Z")
    pins.rounds = [[accepted]]
    world.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)
    world.settle(m)
    assert not [t for t in todo(world, m) if t.kind == "cli_stopped"]
    assert not any(st.disabled for st in offerings_of(m, "claude"))


def test_a_drift_of_the_previous_version_is_said_and_its_run_comes_back_on(world: World) -> None:
    """Review behaviour-3 (a): a run of the previous version drifted after the newer one was
    followed: the store no longer keeps it to go back to, the run's offerings come back on
    with the current version and a WARN event says so."""
    m = world.start()
    world.apply(m)
    drift_run(m, "claude", "A1", version="2.1.336")
    dropped = cliver.Rollback(
        harness="claude",
        rolled_back=False,
        from_version="2.1.336",
        to_version="2.1.401",
        exe="/store/claude/2.1.401/claude",
        reason="harness_drift",
        again=True,
        previous_dropped=True,
        message_ko="claude 2.1.336: 이전 버전에도 이상",
    )
    m.on_cli_rollback(dropped, run_id="A1")
    assert not any(st.disabled for st in offerings_of(m, "claude"))
    (ev,) = about(world, m, core_mod.KIND_CLI_VERSION, "cli_previous_dropped")
    assert ev["level"] == "warn" and ev["payload"]["from_version"] == "2.1.336"


def test_the_runs_codes_card_and_forced_update_reach_the_store(world: World) -> None:
    """Review safety-1 / behaviour-4: the store hears what showed a drift and on which card,
    and that the vendor refused the version (its run has no init event to say which)."""
    pins = FakePins()
    m = world.start(cli=pins)
    m.note_cli_run(
        "claude",
        "/x",
        launched=True,
        stopped=False,
        drift=True,
        codes=("permission_mode_mismatch",),
        card="C9",
    )
    assert pins.kws[-1] == {"codes": ("permission_mode_mismatch",), "card": "C9", "upgrade": False}


def test_pinned_exe_counts_probation_against_the_version_it_handed_out() -> None:
    seen: list[tuple[str, str | None, bool]] = []

    class Store:
        def ensure_pinned(self, capability):
            return cliver.Pinned(
                harness=capability.harness, action="kept", exe="/s/claude/2.1.401/claude", version="2.1.401"
            )

        def follow_up(self, capability):
            if capability.harness == "agy":
                raise OSError("disk full")
            return promoted()

        def note_attempt(self, harness, version, *, drift, reason="harness_drift"):
            seen.append((harness, version, drift))

    pins = main_mod.PinnedExe(Store())
    exe = pins("claude")
    pins.note_attempt("claude", exe, drift=True)
    pins.note_attempt("claude", "/somewhere/else", drift=False)
    assert seen == [("claude", "2.1.401", True), ("claude", None, False)]
    got = {f.harness: f for f in pins.follow_up()}
    assert got["claude"].action == "promoted"
    assert got["agy"].action == "none" and "OSError" in got["agy"].message_ko


def test_launches_accept_the_versions_orch_followed() -> None:
    @dataclasses.dataclass(frozen=True)
    class Spec:
        allowed_cli_versions: frozenset[str] = frozenset()

    @dataclasses.dataclass(frozen=True)
    class Launch:
        allowed_cli_versions: frozenset[str] = frozenset()

    class Adapter:
        harness = "claude"

        def __init__(self) -> None:
            self.specs: list[Spec] = []

        def build_launch(self, spec: Spec) -> Launch:
            self.specs.append(spec)
            return Launch()

    a = Adapter()
    allowed = {"claude": frozenset({"2.1.401"})}
    assert main_mod.follow_allowed_versions(a, lambda h: allowed[h]) is a  # type: ignore[arg-type]
    launch = a.build_launch(Spec(frozenset({"9.9.9"})))
    assert a.specs[-1].allowed_cli_versions == {"9.9.9", "2.1.401"}
    assert launch.allowed_cli_versions == {"2.1.401"}
    allowed["claude"] = frozenset()  # read per launch: a rollback takes effect at once
    assert a.build_launch(Spec()).allowed_cli_versions == frozenset()


# ---------------------------------------------------------------- agy login (decision 5)


class LoginChecks:
    def __init__(self, *results: AgyLoginResult) -> None:
        self.results = list(results)
        self.calls = 0

    def __call__(self) -> AgyLoginResult:
        self.calls += 1
        return self.results[min(self.calls, len(self.results)) - 1]


def test_agy_login_missing_turns_agy_off_and_back_on_once_logged_in(world: World) -> None:
    checks = LoginChecks(AgyLoginResult("auth", "Request had invalid authentication credentials."))
    m = world.start(agy_login=checks)
    world.settle(m)
    assert checks.calls == 0  # no agy offering yet: nothing to check
    world.apply(m)  # agy offerings come on: checked now
    world.settle(m)
    assert checks.calls == 1
    agy = offerings_of(m, "agy")
    assert agy and all(st.disabled and st.disabled_reason.startswith("agy 로그인 필요") for st in agy)
    assert not any(st.disabled for st in offerings_of(m, "claude"))
    off = world.events(m, events.Kind.OFFERING_DISABLED.value)
    assert {e["subjects"]["offering"] for e in off} == {st.offering.id for st in agy}
    assert all(e["level"] == "high" for e in off)
    (ev,) = about(world, m, core_mod.KIND_AGY_LOGIN, "agy_login")
    assert ev["level"] == "high" and ev["payload"]["state"] == "auth"
    (item,) = [t for t in todo(world, m) if t.kind == "agy_login"]
    assert item.op is None and "agy 로그인 필요" in item.label_ko and "Google" in item.label_ko

    checks.results = [AgyLoginResult("ok")]
    world.clock.advance(core_mod.AGY_LOGIN_RECHECK_S + 1)
    world.settle(m)
    assert checks.calls == 2
    assert not any(st.disabled for st in offerings_of(m, "agy"))
    assert store.kv_get(m.conn, render.AGY_LOGIN_KV) is None
    assert about(world, m, core_mod.KIND_AGY_LOGIN, "agy_login")[-1]["level"] == "info"
    assert not [t for t in todo(world, m) if t.kind == "agy_login"]

    # Next check in 6 h; turning an agy offering on checks at once.
    world.clock.advance(core_mod.AGY_LOGIN_RECHECK_S + 1)
    world.settle(m)
    assert checks.calls == 2
    oid = offerings_of(m, "agy")[0].offering.id
    world.ok(m, "offering_disable", {"offering_id": oid})
    world.ok(m, "offering_enable", {"offering_id": oid})
    world.settle(m)
    assert checks.calls == 3


def test_agy_offerings_back_on_after_a_rollback_check_the_login_at_once(world: World) -> None:
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_login=checks)
    world.apply(m)
    world.settle(m)
    assert checks.calls == 1
    drift_run(m, "agy", "A1", version="1.7.0")
    assert all(st.disabled for st in offerings_of(m, "agy"))
    m.on_cli_rollback(
        cliver.Rollback(
            harness="agy", rolled_back=True, from_version="1.7.0", to_version="1.6.0", exe=None, reason="x"
        ),
        run_id="A1",
    )
    world.settle(m)
    assert not any(st.disabled for st in offerings_of(m, "agy"))
    assert checks.calls == 2  # not 6 h later


AUTH_INVALID = Classification(outcome=Outcome.AUTH_INVALID, reason="401", counts_as_failure=False)


def test_auth_invalid_on_the_last_agy_offering_checks_the_login(world: World) -> None:
    """I1 (a): the person left one agy offering on; its run ends in auth_invalid and turns
    it off. The login is checked at once all the same, the item appears, and after the
    login it comes back on; the one the person turned off stays off."""
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_login=checks)
    world.apply(m)
    world.settle(m)
    assert checks.calls == 1
    last, *rest = [st.offering for st in offerings_of(m, "agy")]
    assert rest
    for o in rest:
        world.ok(m, "offering_disable", {"offering_id": o.id})
    world.settle(m)
    calls = checks.calls
    checks.results = [AgyLoginResult("auth", "not signed in")]
    with m.conn:
        m.apply_router_actions(last, AUTH_INVALID, "1.6.0")
    world.settle(m)
    assert checks.calls == calls + 1  # not 6 h later
    assert [t.kind for t in todo(world, m)].count("agy_login") == 1
    assert store.get_offering(m.conn, last.id).disabled_reason.startswith(core_mod.AGY_LOGIN_OFF_KO)

    checks.results = [AgyLoginResult("ok")]
    world.clock.advance(core_mod.AGY_LOGIN_RECHECK_S + 1)
    world.settle(m)
    assert not store.get_offering(m.conn, last.id).disabled
    assert all(store.get_offering(m.conn, o.id).disabled for o in rest)
    assert "agy_login" not in [t.kind for t in todo(world, m)]


def test_auth_invalid_offering_comes_back_with_the_rest_after_the_login(world: World) -> None:
    """I1 (b): auth_invalid on high turns high off; the check turns medium off. After the
    login both come back on, not only the one the check turned off."""
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_login=checks)
    world.apply(m)
    world.settle(m)
    high, medium = (st.offering for st in offerings_of(m, "agy"))
    checks.results = [AgyLoginResult("auth", "not signed in")]
    with m.conn:
        m.apply_router_actions(high, AUTH_INVALID, "1.6.0")
    world.settle(m)
    assert all(st.disabled for st in offerings_of(m, "agy"))
    checks.results = [AgyLoginResult("ok")]
    world.clock.advance(core_mod.AGY_LOGIN_RECHECK_S + 1)
    world.settle(m)
    assert not store.get_offering(m.conn, high.id).disabled
    assert not store.get_offering(m.conn, medium.id).disabled


def test_auth_invalid_with_the_login_fine_leaves_that_offering_and_a_leaked_one_off(world: World) -> None:
    """An auth_invalid whose login check says 'ok' has another cause: that offering stays
    off for the person (no enable, fail, disable loop). A leaked one is never relabeled."""
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_login=checks)
    world.apply(m)
    world.settle(m)
    high, medium = (st.offering for st in offerings_of(m, "agy"))
    with m.conn:
        store.disable_offering(m.conn, medium.id, schedule.LEAK_DISABLED_REASON, now=m.now())
        m.emit(
            events.Kind.OFFERING_DISABLED,
            events.Level.HIGH,
            subjects={"offering": medium.id},
            payload={"reason": schedule.LEAK_DISABLED_REASON},
        )
        m.apply_router_actions(medium, AUTH_INVALID, "1.6.0")  # overwrites the leak's reason
        m.apply_router_actions(high, AUTH_INVALID, "1.6.0")
    calls = checks.calls
    world.settle(m)
    assert checks.calls == calls + 1
    auth_ko = disable_reason_ko(Outcome.AUTH_INVALID)
    assert store.get_offering(m.conn, high.id).disabled_reason == auth_ko
    checks.results = [AgyLoginResult("auth", "expired")]
    world.ok(m, "offering_enable", {"offering_id": high.id})  # asks for a check at once
    world.settle(m)
    assert store.get_offering(m.conn, high.id).disabled_reason.startswith(core_mod.AGY_LOGIN_OFF_KO)
    assert store.get_offering(m.conn, medium.id).disabled_reason == auth_ko  # leaked: not relabeled
    checks.results = [AgyLoginResult("ok")]
    world.clock.advance(core_mod.AGY_LOGIN_RECHECK_S + 1)
    world.settle(m)
    assert not store.get_offering(m.conn, high.id).disabled
    assert store.get_offering(m.conn, medium.id).disabled


def test_auth_invalid_from_a_logged_out_login_home_is_not_held_against_the_offering(
    world: World, tmp_path: Path
) -> None:
    """Two login homes, home 2 logged out. A run there ends in auth_invalid and turns its
    offering off; the forced check finds home 1 logged in and home 2 not: home 2 takes no
    run, the person is told to log it in, and the offering comes back on. One whose run
    was in home 1 stays off (another cause)."""
    h1, h2 = tmp_path / "agy-homes" / "1", tmp_path / "agy-homes" / "2"
    for h in (h1, h2):
        h.mkdir(parents=True, mode=0o700)
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_homes=(h1, h2), agy_login=checks)
    world.apply(m)
    world.settle(m)
    assert checks.calls == 1 and m.pick_login_home("agy") == h1
    high, medium = (st.offering for st in offerings_of(m, "agy"))
    checks.results = [AgyLoginResult("ok", "home 2: not signed in", bad_homes=frozenset({h2}))]
    with m.conn:
        m.apply_router_actions(high, AUTH_INVALID, "1.6.0", login_home=h2)
        m.apply_router_actions(medium, AUTH_INVALID, "1.6.0", login_home=h1)
    world.settle(m)
    assert checks.calls == 2
    assert not store.get_offering(m.conn, high.id).disabled
    assert store.get_offering(m.conn, medium.id).disabled_reason == disable_reason_ko(Outcome.AUTH_INVALID)

    def warnings() -> list[dict[str, Any]]:
        return [e for e in about(world, m, core_mod.KIND_AGY_LOGIN, "agy_login") if e["level"] == "warn"]

    (warn,) = warnings()
    assert warn["payload"]["not_logged_in"] == ["2"]
    agy = SimpleNamespace(harness="agy")
    m.running["held"] = SimpleNamespace(login_home=h1, place=core_mod.MAC_PLACE, offering=agy)
    try:
        assert m.pick_login_home("agy") is None  # never home 2
    finally:
        m.running.pop("held", None)
    # the same answer again: no new warning
    world.clock.advance(core_mod.AGY_LOGIN_EVERY_S + 1)
    world.settle(m)
    assert checks.calls == 3
    assert len(warnings()) == 1


def test_a_login_home_no_check_has_seen_takes_no_run(world: World, tmp_path: Path) -> None:
    """A home that is not made yet, or that a policy apply added after the last check,
    takes no run while a checked home is logged in."""
    h1, h2, h3 = (tmp_path / "agy-homes" / str(n) for n in (1, 2, 3))
    h1.mkdir(parents=True, mode=0o700)
    checks = LoginChecks(AgyLoginResult("ok"))
    m = world.start(agy_homes=(h1, h2), agy_login=checks)
    world.apply(m)
    world.settle(m)
    held = SimpleNamespace(login_home=h1, place=core_mod.MAC_PLACE, offering=SimpleNamespace(harness="agy"))
    m.running["held"] = held
    try:
        assert m.pick_login_home("agy") is None  # home 2 was never made
        h2.mkdir(mode=0o700)
        assert m.pick_login_home("agy") == h2  # made, and the check saw it
        h3.mkdir(mode=0o700)
        m._agy_homes = (h1, h3)  # a policy apply swapped home 2 for home 3
        assert m.pick_login_home("agy") is None  # not checked yet
    finally:
        m.running.pop("held", None)
    m.request_agy_login_check()
    world.settle(m)
    m.running["held"] = held
    try:
        assert m.pick_login_home("agy") == h3
    finally:
        m.running.pop("held", None)


def test_agy_login_check_that_cannot_tell_turns_nothing_off(world: World) -> None:
    checks = LoginChecks(AgyLoginResult("error", "agy usage가 30초 안에 답하지 않음"))
    m = world.start(agy_login=checks)
    world.apply(m)
    world.settle(m)
    world.clock.advance(core_mod.AGY_LOGIN_EVERY_S + 1)
    world.settle(m)
    assert checks.calls == 2
    assert not any(st.disabled for st in offerings_of(m, "agy"))
    evs = about(world, m, core_mod.KIND_AGY_LOGIN, "agy_login")
    assert len(evs) == 1 and evs[0]["level"] == "info"  # one event per new problem
    assert not [t for t in todo(world, m) if t.kind == "agy_login"]


def test_agy_usage_answers_are_classified() -> None:
    usage = (FIXTURES / "agy" / "synthetic_usage.json").read_text(encoding="utf-8")
    auth_err = (FIXTURES / "agy" / "synthetic_auth_failure.stderr.txt").read_text(encoding="utf-8")
    c = main_mod.classify_agy_usage
    assert c(0, usage, "").state == "ok"
    assert c(0, "{}", "").state == "error"
    assert c(0, json.dumps({"groups": []}), "").state == "error"
    r = c(1, "", auth_err)
    assert r.state == "auth" and "authentication" in r.reason_ko
    assert c(1, "", "Error: not signed in. Run agy to log in.\n").state == "auth"
    assert c(1, "", "dial tcp: lookup cloudcode-pa.googleapis.com: no such host\n").state == "error"
    assert c(1, "", "retrying in 401 ms\n").state == "error"  # a bare number is not a login
    assert c(2, "", "").reason_ko == "종료 코드 2"


def test_agy_login_probe_runs_only_the_free_usage_command(tmp_path: Path) -> None:
    usage = (FIXTURES / "agy" / "synthetic_usage.json").read_text(encoding="utf-8")
    calls: list[tuple[list[str], dict[str, Any]]] = []

    def run(argv, **kw):
        calls.append((list(argv), kw))
        return SimpleNamespace(returncode=0, stdout=usage.encode(), stderr=b"")

    env = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home", "LANG": "C", "SECRET_TOKEN": "x"}
    home = tmp_path / "agy-homes" / "1"
    home.mkdir(parents=True)
    # In orch's login home (owner decision 2026-12-07), never the HOME of the environment.
    probe = main_mod.AgyLoginProbe(lambda h: f"/pinned/{h}", homes=(home,), run=run, environ=env)
    assert probe() == AgyLoginResult("ok")
    ((argv, kw),) = calls
    assert argv == ["/pinned/agy", "usage", "--output-format", "json"]
    assert kw["timeout"] == main_mod.AGY_USAGE_TIMEOUT_S == 30.0
    assert kw["stdin"] is subprocess.DEVNULL and kw["cwd"] == str(home)
    assert kw["env"] == {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home),
        "LANG": "C",
        **agy_mod.AUTOUPDATE_ENV,
    }

    def slow(argv, **kw):
        raise subprocess.TimeoutExpired(argv, kw["timeout"])

    r = main_mod.AgyLoginProbe(lambda h: "/pinned/agy", homes=(home,), run=slow, environ=env)()
    assert r.state == "error" and "30초" in r.reason_ko

    def no_agy(h: str) -> str:
        raise main_mod.DetectionFailed(h, (Problem(code="exe_missing"),))

    assert main_mod.AgyLoginProbe(no_agy, homes=(home,), run=run, environ=env)().state == "error"
    assert len(calls) == 1
    # a login home that does not exist yet: not logged in, agy is not run
    missing = main_mod.AgyLoginProbe(
        lambda h: "/pinned/agy", homes=(tmp_path / "none",), run=run, environ=env
    )()
    assert missing.state == "auth" and "orch-p0 agy-login" in missing.reason_ko
    assert len(calls) == 1
    # No usable agy: "error" (nothing turned off) also for a home that does not exist, so
    # the to-do is the CLI's, not a login that would fail the same way.
    for homes in ((tmp_path / "none",), (home, tmp_path / "none"), ()):
        r = main_mod.AgyLoginProbe(no_agy, homes=homes, run=run, environ=env)()
        assert r.state == "error" and "agy를 쓸 수 없어" in r.reason_ko, homes
    assert len(calls) == 1


def test_agy_login_probe_checks_every_login_home(tmp_path: Path) -> None:
    """Owner decision 2026-12-07: one ``agy usage`` per login home, HOME set to that home.
    Any home logged in: "ok", the others are bad homes (no run goes there). None: "auth"
    with the login command."""
    usage = (FIXTURES / "agy" / "synthetic_usage.json").read_text(encoding="utf-8")
    prompt = "Authentication required. Please visit the URL to log in:\n  <oauth-url>\n"
    h1, h2 = tmp_path / "1", tmp_path / "2"
    h1.mkdir()
    h2.mkdir()
    logged_in = {h1}
    homes_seen: list[str] = []

    def run(argv, **kw):
        homes_seen.append(kw["env"]["HOME"])
        if Path(kw["env"]["HOME"]) in logged_in:
            return SimpleNamespace(returncode=0, stdout=usage.encode(), stderr=b"")
        return SimpleNamespace(returncode=1, stdout=b"", stderr=prompt.encode())

    probe = main_mod.AgyLoginProbe(lambda h: "/pinned/agy", homes=lambda: (h1, h2), run=run, environ={})
    r = probe()
    assert r.state == "ok" and r.bad_homes == frozenset({h2}) and "1/2" in r.reason_ko
    assert homes_seen == [str(h1), str(h2)]
    logged_in.clear()
    r = probe()
    assert r.state == "auth" and r.bad_homes == frozenset({h1, h2})
    assert r.reason_ko.startswith("orch-p0 agy-login")
    assert probe.quota_left("gemini-3.1-pro", h2) is None  # not logged in there: cannot tell
    assert main_mod.AgyLoginProbe(lambda h: "/pinned/agy", homes=(), run=run, environ={})().state == "auth"


# ---------------------------------------------------------------- keeping awake (decision 5)


def test_mac_stays_awake_only_while_a_card_moves_without_the_person(world: World) -> None:
    told: list[bool] = []
    m = world.start(awake=told.append)
    world.apply(m)
    m.tick()
    assert told[-1] is False  # nothing to do

    world.ok(m, "pause")
    _, (cid, eid) = world.ready(m, "CH1", behave={"C00001": [SLEEP], "C00002": [SLEEP]})
    m.tick()
    assert told[-1] is False  # paused: the ready cards wait on the person

    world.ok(m, "resume", {"scope": "all"})
    world.drive(m, lambda: bool(m.running), timeout=30, step=0.0)
    m.tick()
    assert told[-1] is True

    world.ok(m, "stop", {"scope": "all"})
    world.drive(m, lambda: not m.running and m.idle(), timeout=30, step=0.0)
    m.tick()
    assert told[-1] is False  # a full stop waits on the person


def test_ready_cards_no_offering_can_run_let_the_mac_sleep(world: World) -> None:
    told: list[bool] = []
    m = world.start(awake=told.append)
    world.apply(m)
    for st in store.list_offerings(m.conn):
        world.ok(m, "offering_disable", {"offering_id": st.offering.id})
    _, (cid, eid) = world.ready(m, "CH1", behave={"C00001": [SLEEP], "C00002": [SLEEP]})
    m.tick()
    m.tick()
    assert world.state(m, cid) is CardState.READY
    assert cid in m.person_waits()
    assert told[-1] is False

    world.ok(m, "offering_enable", {"offering_id": "claude.claude_plan.alt_tier.medium"})
    m.tick()
    assert told[-1] is True  # the chore card moves again


def test_shutdown_releases_the_keep_awake(world: World) -> None:
    told: list[bool] = []
    m = world.start(awake=told.append)
    m._awake = True  # as after a tick that wanted it
    m.shutdown(timeout=5)
    assert told[-1] is False


class FakeCaffeinate:
    def __init__(self) -> None:
        self.alive = True
        self.terminated = False

    def poll(self) -> int | None:
        return None if self.alive else 0

    def terminate(self) -> None:
        self.terminated = True
        self.alive = False

    def wait(self, timeout: float | None = None) -> int:
        return 0

    def kill(self) -> None:
        self.alive = False


def test_keep_awake_starts_once_restarts_after_a_pause_and_ends_when_not_needed() -> None:
    procs: list[FakeCaffeinate | None] = []
    t = {"now": 0.0}

    def start() -> FakeCaffeinate | None:
        p = FakeCaffeinate()
        procs.append(p)
        return p

    ka = main_mod.KeepAwake(start=start, retry_s=60.0, clock=lambda: t["now"])
    ka(False)
    assert procs == []
    ka(True)
    ka(True)
    assert len(procs) == 1 and ka.holding
    ka(False)
    assert procs[0].terminated and not ka.holding
    ka(True)
    assert len(procs) == 2
    procs[1].alive = False  # caffeinate exited by itself
    t["now"] += 10
    ka(True)
    assert len(procs) == 2  # waits retry_s before starting again
    t["now"] += 60
    ka(True)
    assert len(procs) == 3 and ka.holding

    failed = main_mod.KeepAwake(start=lambda: None, retry_s=60.0, clock=lambda: t["now"])
    failed(True)
    failed(True)
    assert not failed.holding  # no caffeinate (another platform): never an error


# ---------------------------------------------------------------- commit identity (decision 4)


def test_merge_commits_carry_the_stored_commit_identity(world: World, monkeypatch) -> None:
    ident = CommitIdentity("Example Owner", "owner@example.invalid")
    monkeypatch.setattr(core_mod.owner_names, "load_commit_identity", lambda paths: ident)
    m = world.start()
    assert m.canonicals.identity == ident and m.canonicals.git.identity == ident
    gid, _cards = world.ready(m, "CH1")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    out = m.canonical("R1").run(["log", "-1", "--format=%an <%ae>|%cn <%ce>", "refs/heads/main"])
    assert (
        out.stdout.decode().strip()
        == "Example Owner <owner@example.invalid>|Example Owner <owner@example.invalid>"
    )


def test_an_injected_identity_wins_over_the_stored_one(world: World, monkeypatch) -> None:
    def boom(paths):
        raise AssertionError("not read when one is given")

    monkeypatch.setattr(core_mod.owner_names, "load_commit_identity", boom)
    ident = CommitIdentity("Someone", "someone@example.invalid")
    m = world.start(commit_identity=ident)
    assert m.canonicals.git.identity == ident


# ---------------------------------------------------------------- refusals (decision 2)


def test_refused_requests_are_recorded_on_the_main_thread(world: World) -> None:
    m = world.start()
    m.note_refusal(Refusal(reason="agent_cli_ancestor", level=PeerLevel.DENY, op="unhold", name="claude"))
    m.note_refusal(Refusal(reason="agent_host_app", level=PeerLevel.STOP_ONLY, op="pause", name=None))
    assert about(world, m, core_mod.KIND_PEER_REFUSED, "peer_refused") == []  # not yet: main thread
    m.tick()
    evs = about(world, m, core_mod.KIND_PEER_REFUSED, "peer_refused")
    assert [(e["level"], e["payload"]["reason"]) for e in evs] == [
        ("warn", "agent_cli_ancestor"),
        ("info", "agent_host_app"),
    ]
    assert evs[0]["payload"]["op"] == "unhold" and "name" not in evs[1]["payload"]
