"""Review fixes, judge cluster, second pass (R40, R86, R87).

R87: a failure that belongs to the verify offering (adapter, CLI detection, credential)
moves the card to the next verify offering; a manager-side preparation failure is
retried without blaming the offering and reported once.
R40: a build worker group that is still alive is checked before any snapshot work,
reported once, and shown to a person after a while.
R86: the size note covers cards with untrusted inputs (§16.7).
"""

from __future__ import annotations

import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from orch import creds, judge
from orch.gitops import RepoLockTimeout
from orch.manager import judging
from orch.manager.judging import JudgeMixin
from orch.model import CardState, Size
from orch.store import repo as store
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

TWO_VERIFY = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "medium" }]
"""


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def verifier_harnesses(m: Any, card_id: str) -> list[str]:
    rows = m.conn.execute("SELECT verifier_offering FROM verdicts WHERE card_id = ?", (card_id,)).fetchall()
    return [r[0].split(".")[0] for r in rows]


def card_events(world: World, m: Any, kind: str, card_id: str, text: str) -> list[dict[str, Any]]:
    return [
        e
        for e in world.events(m, kind)
        if e["subjects"].get("card") == card_id and text in str(e["payload"].get("reason", ""))
    ]


def tick_for(world: World, m: Any, seconds: float, step: float) -> None:
    end = world.clock() + seconds
    while world.clock() < end:
        m.tick()
        world.clock.advance(step)
        time.sleep(0.01)


# --------------------------------------------------------------------------- R87: offering setup


def test_verify_cli_detection_failure_falls_back_to_the_next_verify_offering_r87(world: World) -> None:
    def exe_for(harness: str) -> str:
        if harness == "agy":
            raise RuntimeError("agy: detect_version_unknown")  # PinnedExe on a failed detect
        return str(world.bin / harness)

    world.write_routes(TWO_VERIFY)
    m = world.start(exe_for=exe_for)
    _, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120, step=60.0)
    assert verifier_harnesses(m, cid) == ["claude"]
    agy = [o for o in store.list_offerings(m.conn) if o.offering.harness == "agy"]
    assert agy and all(o.disabled and "detect_version_unknown" in (o.disabled_reason or "") for o in agy)
    for c in (cid, eid):
        assert card_events(world, m, "verdict", c, "관리 프로그램 오류") == []
    # The harness went off at the first failure: each card met the broken CLI at most once.
    for c in (cid, eid):
        assert len(card_events(world, m, "verdict", c, "판정자 준비 실패")) <= 1


@pytest.mark.parametrize("read_error", [False, True], ids=["missing", "keychain-busy"])
def test_verify_credential_failure_falls_back_to_the_next_verify_offering_r87(
    world: World, monkeypatch: pytest.MonkeyPatch, read_error: bool
) -> None:
    real = creds.credential_for

    def credential_for(offering: Any, source: Any) -> Any:
        if offering.harness == "agy":  # only the verify role uses agy here
            if read_error:
                raise creds.CredentialReadError("키체인을 읽지 못했습니다 (security 종료 코드 36)")
            raise creds.CredentialError("google_plan 경로를 쓸 수 없습니다")
        return real(offering, source)

    monkeypatch.setattr(creds, "credential_for", credential_for)
    world.write_routes(TWO_VERIFY)
    m = world.start()
    _, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120, step=60.0)
    assert verifier_harnesses(m, cid) == ["claude"]
    agy = [o for o in store.list_offerings(m.conn) if o.offering.harness == "agy"]
    if read_error:  # it may pass by itself: skipped for this card, not turned off
        assert agy and not any(o.disabled for o in agy)
    else:
        assert any(o.disabled and "자격증명" in (o.disabled_reason or "") for o in agy)
    for c in (cid, eid):
        assert card_events(world, m, "verdict", c, "관리 프로그램 오류") == []


def test_preparation_failure_is_retried_on_the_same_offering_and_reported_once_r87(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    real = judge.prepare_snapshot
    fails = {"left": 4, "done": 0}

    def busy(*a: Any, **k: Any) -> Any:
        if fails["left"] > 0:
            fails["left"] -= 1
            fails["done"] += 1
            raise RepoLockTimeout("repository lock busy: R1.git.lock")
        return real(*a, **k)

    monkeypatch.setattr(judge, "prepare_snapshot", busy)
    m = world.start()
    _, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=180, step=30.0)
    assert fails["done"] == 4
    assert verifier_harnesses(m, cid) == ["agy"]  # never blamed, never fell back
    prep_ko = "판정 준비 중 관리 프로그램 오류"  # judging.PREP_FAILED_KO
    warns = card_events(world, m, "verdict", cid, prep_ko) + card_events(world, m, "verdict", eid, prep_ko)
    assert 1 <= len(warns) <= 2  # at most one per card, not one per retry


# --------------------------------------------------------------------------- R40: builder alive


def test_live_builder_is_checked_before_any_snapshot_and_shown_after_a_while_r40(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    gone = {"at": float("inf")}

    def builder_alive(pgid: Any, live_pgids: Any = None) -> str | None:
        if pgid is None or world.clock() >= gone["at"]:
            return None
        return f"pgid {pgid} still has members"

    monkeypatch.setattr(judge, "builder_alive", builder_alive)
    real, preps = judge.prepare_snapshot, {"n": 0}

    def counting(*a: Any, **k: Any) -> Any:
        preps["n"] += 1
        return real(*a, **k)

    monkeypatch.setattr(judge, "prepare_snapshot", counting)
    world.write_routes(TWO_VERIFY)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: "구현 작업자" in m.waiting_reason.get(cid, ""), timeout=90, step=1.0)
    p0 = preps["n"]
    tick_for(world, m, 5 * 60, 10.0)
    world.settle(m)
    assert preps["n"] == p0  # no snapshot, no git work while the group lives
    assert len(card_events(world, m, "verdict", cid, judge.BUILDER_ALIVE_KO)) == 1
    assert cid not in m.judge_waiting and m.judge_excluded.get(cid) is None
    tick_for(world, m, judging.JUDGE_BUILDER_HOLD_S, 10.0)
    assert judge.BUILDER_ALIVE_KO in m.judge_waiting.get(cid, "")  # shown under 결정 필요
    assert len(card_events(world, m, "verdict", cid, judge.BUILDER_ALIVE_KO)) == 1
    gone["at"] = world.clock()
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90, step=10.0)
    assert verifier_harnesses(m, cid) == ["agy"] and cid not in m.judge_waiting


def test_refusal_inside_run_judge_is_reported_once_r40(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    kw = dict(judge.run_judge.__kwdefaults__)
    kw["live_pgids"] = lambda pgids: list(pgids)  # only run_judge sees the group alive
    monkeypatch.setattr(judge.run_judge, "__kwdefaults__", kw)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: "구현 작업자" in m.waiting_reason.get(cid, ""), timeout=90, step=1.0)
    tick_for(world, m, 5 * 60, 10.0)
    world.settle(m)
    assert len(card_events(world, m, "verdict", cid, judge.BUILDER_ALIVE_KO)) == 1
    assert m.judge_excluded.get(cid) is None


def test_builder_alive_helper() -> None:
    assert judge.builder_alive(None) is None
    assert judge.builder_alive(4242, lambda p: []) is None
    assert judge.builder_alive(4242, lambda p: list(p)) == "pgid 4242 still has members"

    def refuse(p: Any) -> list[int]:
        raise ValueError("refusing pgid 1")

    assert judge.builder_alive(1, refuse) == "refusing pgid 1"  # never "gone"


# --------------------------------------------------------------------------- R86: untrusted inputs


class _NoChanges:
    def changes(self, a: str, b: str, exclude_globs: Any = ()) -> list[Any]:
        return []

    def numstat(self, a: str, b: str, exclude_globs: Any = ()) -> list[Any]:
        return []


@pytest.mark.parametrize("untrusted", [True, False])
def test_size_note_counts_untrusted_inputs_r86(untrusted: bool) -> None:
    card = SimpleNamespace(id="C1", spec=SimpleNamespace(size_planned=Size.SMALL, untrusted_inputs=untrusted))
    owner = SimpleNamespace(_log=lambda s: None)
    note = JudgeMixin._size_note(owner, _NoChanges(), card, "t1", "t2", ())  # type: ignore[arg-type]
    if untrusted:
        assert note is not None and note.startswith("크기 상향: small → standard") and "오염된" in note
    else:
        assert note is None
