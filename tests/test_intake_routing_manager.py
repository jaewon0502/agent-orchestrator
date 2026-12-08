"""Manager-level checks of the intake and routing items of the code-enforcement round.

DN-05: a card that needs an R2 worker never starts on the Mac R1 (§6.1, P1c places R2).
DN-14: card add reads main's files; the start re-reads the start tree before a paid run.
DN-18: a build whose pinned tests import a module it cannot make is held before its run.
DN-20: a ``per_home`` CLI (agy) runs one process per login home: workers and judges wait.
DN-24: a build offering whose every other-model judge is off is not used, with a to-do.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from orch import cards, router
from orch.gitops import TreeEntry
from orch.manager.core import AgyLoginResult
from orch.manager.schedule import UNBUILDABLE_IMPORT_KO
from orch.model import CardState, HoldKind, NoticeKind
from orch.router import BundleState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import (
    CALC_WITH_MUL,
    RED_TEST,
    World,
    chore,
    chores_goal,
    e2e,
    mul_cards,
    notes_e2e_test,
)
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def set_main_file(m: Any, path: str, text: str | None) -> None:
    """Move main to a commit that adds or changes (``text``) or removes (None) one file."""
    c = m.canonical("R1")
    with c.lock():
        old = c.rev_parse("refs/heads/main")
        entries = dict(c.ls_tree(c.tree_of(old)))
        if text is None:
            del entries[path]
        else:
            blob = c.run(["hash-object", "-w", "--stdin"], input=text.encode()).stdout.strip().decode()
            entries[path] = TreeEntry("100644", "blob", blob)
        new = c.commit_tree(c.write_tree(entries), [old], f"another merge moves {path}")
        assert c.update_ref_cas("refs/heads/main", new, old)


def cards_json(data: Any) -> str:
    return json.dumps(data, ensure_ascii=False)


# --------------------------------------------------------------------------- DN-05


def test_stored_untrusted_card_is_held_not_started_on_the_mac_dn05(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A card stored before intake refused it (``untrusted_inputs``) is held, never run in R1."""
    cards_, plan = chores_goal("CH1")
    cards_[0]["untrusted_inputs"] = True
    world.behave(plan)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    with monkeypatch.context() as mp:
        mp.setattr(cards, "placement_problem", lambda spec, runners=None: None)  # an older intake
        cid, _eid = world.add_cards(m, gid, cards_)
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    assert world.attempts(m, cid) == [] and world.attempts_by(cid) == 0
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert "untrusted_inputs" in (hold.reason or "") and "P1c" in (hold.reason or "")
    # Intake as it is now refuses such a card outright.
    other = {**chore("CH2"), "untrusted_inputs": True}
    resp = world.op(m, "card_add", {"goal_id": gid, "cards_json": cards_json([other])})
    assert not resp.ok and "P1c" in str(resp.error)


# --------------------------------------------------------------------------- DN-14


def test_card_add_refuses_a_context_file_nobody_provides_dn14(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    card = {**chore("CH1"), "context_files": ["docs/spec.md"]}
    data = [card, e2e(notes_e2e_test("CH1"))]
    resp = world.op(m, "card_add", {"goal_id": gid, "cards_json": cards_json(data)})
    assert not resp.ok and "docs/spec.md" in str(resp.error)
    assert store.list_cards(m.conn, repo_id="R1") == []  # nothing stored
    # Once main has it the card is taken; a main file its instructions name outside
    # the card's paths comes back as a note for the author.
    set_main_file(m, "docs/spec.md", "spec\n")
    card["instructions"] = "calc.py를 보고 notes 파일을 쓴다"
    res = world.ok(m, "card_add", {"goal_id": gid, "cards_json": cards_json(data)})
    assert len(res["card_ids"]) == 2
    assert any("'calc.py'" in n for n in res["notes_ko"]), res["notes_ko"]


def test_context_file_gone_from_main_holds_before_a_paid_run_dn14(world: World) -> None:
    cards_, plan = chores_goal("CH1")
    cards_[0]["context_files"] = ["README.md"]
    world.behave(plan)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    cid, _eid = world.add_cards(m, gid, cards_)
    set_main_file(m, "README.md", None)  # another merge removed it before the card started
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    assert world.attempts(m, cid) == [] and world.attempts_by(cid) == 0
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert "context_files" in (hold.reason or "") and "README.md" in (hold.reason or "")


# --------------------------------------------------------------------------- DN-18

PKG_RED = (
    "def test_mul():\n    from pkg.extra import mul\n\n    assert mul(2, 3) == 6\n\n\n"
    "def test_mul_zero():\n    from pkg.extra import mul\n\n    assert mul(5, 0) == 0\n"
)
MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"


@pytest.mark.parametrize("preview", [True, False], ids=["preview", "start-check"])
def test_pinned_tests_importing_what_the_build_cannot_make_hold_it_dn18(world: World, preview: bool) -> None:
    """main has package ``pkg``; the pinned tests import ``pkg.extra``, but the build card
    owns only calc.py: held as a card problem before its paid run. The build preview at
    the test card's red check holds it at the pin; without it, the static check before
    the run does (``UNBUILDABLE_IMPORT_KO``)."""
    m = world.start()
    if not preview:
        m._preview_builds = lambda *a, **kw: []  # type: ignore[method-assign]
    world.apply(m)
    gid = world.goal(m)
    set_main_file(m, "pkg/__init__.py", "")
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": PKG_RED}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, b1) is CardState.HELD, timeout=120)
    assert world.state(m, t1) is CardState.PINNED
    assert world.attempts(m, b1) == [] and world.attempts_by(b1) == 0
    hold = store.card_hold(m.conn, b1)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert "pkg.extra (tests/acceptance/test_mul.py)" in (hold.reason or "")
    assert ((hold.facts or {}).get("check") == "build_preview") is preview
    assert (hold.reason or "").startswith(UNBUILDABLE_IMPORT_KO) is not preview


# --------------------------------------------------------------------------- DN-20

#: The chores run on agy only; the e2e card (claude) has agy as its only other-model judge.
SEAT_ROUTES = """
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
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "medium" }]
"""
SEAT_BUSY = "agy 로그인 홈이 사용 중"


def agy_processes(m: Any) -> int:
    """agy CLI runs the manager has going now (attempts, judges, the login check)."""
    n = sum(1 for ra in m.running.values() if ra.offering.harness == "agy")
    n += sum(
        1 for j in m.side_jobs.values() if j.kind == "judge" and j.offering and j.offering.harness == "agy"
    )
    return n + (1 if m._agy_login_running else 0)


def test_one_agy_process_per_login_home_dn20(world: World) -> None:
    """Two agy chores and an e2e card whose only decision-3 judge is agy: while the agy
    login home is taken all three wait, without asking the person; afterwards no two agy
    processes ever run at once (§4.3 item 2)."""
    world.write_routes(SEAT_ROUTES)
    cards_, plan = chores_goal("CH1", "CH2")
    world.behave(plan)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    c1, c2, e = world.add_cards(m, gid, cards_)
    assert m.take_login_seat("test", "agy")  # e.g. a free `agy usage` call

    def seat_wait(cid: str) -> bool:
        return SEAT_BUSY in (m.waiting_reason.get(cid) or "")

    world.drive(m, lambda: all(seat_wait(c) for c in (c1, c2, e)), timeout=120)
    assert world.state(m, e) is CardState.JUDGING
    assert not (m.person_waits() & {c1, c2}) and e not in m.judge_waiting
    assert world.attempts_by(c1) == world.attempts_by(c2) == 0 and world.judge.calls == []

    m.release_login_seat("test")
    peak = 0

    def done() -> bool:
        nonlocal peak
        peak = max(peak, agy_processes(m))
        return (
            ("agy", "gemini-test") in world.judge.calls
            and world.attempts_by(c1, "agy") >= 1
            and world.attempts_by(c2, "agy") >= 1
        )

    world.drive(m, done, timeout=150)
    assert peak == 1, peak


def test_login_seat_bookkeeping_dn20(world: World) -> None:
    m = world.start()
    assert m.login_busy() == set()
    assert m.take_login_seat("usage:A1", "agy")
    assert m.login_busy() == {"agy"}
    assert not m.take_login_seat("usage:A2", "agy")  # per_home: one at a time
    assert m.take_login_seat("x", "claude") and m.take_login_seat("y", "claude")  # shared home
    assert m.login_busy() == {"agy"}
    m.release_login_seat("usage:A1")
    assert m.login_busy() == set()


def test_each_agy_login_home_is_one_seat(world: World, tmp_path: Path) -> None:
    """Owner decision 2026-12-07: agy runs one process per login home; with two homes two
    agy runs go at once, each in its own home, and a home the login check found logged out
    takes no run."""
    from types import SimpleNamespace

    from orch.manager.core import MAC_PLACE

    h1, h2 = tmp_path / "agy-homes" / "1", tmp_path / "agy-homes" / "2"
    for h in (h1, h2):
        h.mkdir(parents=True, mode=0o700)  # made by `orch-p0 agy login` (home_ready)
    results = [AgyLoginResult("ok", bad_homes=frozenset({h2}))]
    m = world.start(agy_homes=(h1, h2), agy_login=lambda: results[0])
    assert m.agy_homes == (h1, h2) and m.pick_login_home("agy") == h1
    assert m.pick_login_home("claude") is None
    assert m.take_login_seat("a", "agy") and m.login_busy() == set()  # two homes, two seats
    assert m.take_login_seat("b", "agy") and m.login_busy() == {"agy"}
    assert not m.take_login_seat("c", "agy")
    m.release_login_seat("a")
    m.release_login_seat("b")

    held = SimpleNamespace(login_home=h1, place=MAC_PLACE, offering=SimpleNamespace(harness="agy"))
    m.running["held"] = held  # no tick while this stand-in is in
    try:
        assert m.pick_login_home("agy") == h2 and m.login_busy() == set()
    finally:
        m.running.pop("held", None)

    world.apply(m)  # agy offerings come on: the login check runs; home 2 is logged out
    world.settle(m)
    assert m.pick_login_home("agy") == h1
    m.running["held"] = held
    try:
        assert m.pick_login_home("agy") is None and m.login_busy() == {"agy"}
    finally:
        m.running.pop("held", None)


def test_agy_login_check_waits_for_the_seat_dn20(world: World) -> None:
    calls: list[int] = []

    def probe() -> AgyLoginResult:
        calls.append(1)
        return AgyLoginResult("ok")

    m = world.start(agy_login=probe)
    assert m.take_login_seat("worker", "agy")
    world.apply(m)  # agy offerings come on: the check is due now
    world.settle(m)
    assert calls == []
    m.release_login_seat("worker")
    world.settle(m)
    assert calls == [1]


# --------------------------------------------------------------------------- DN-24

#: agy builds first; Claude alt_tier is their only judge of another model.
DN24_ROUTES = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
[roles.build]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "default", effort = "high" },
]
[roles.verify]
offerings = [
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
"""
CLAUDE_VERIFY = "claude.claude_plan.alt_tier.high"
AGY_BUILD = "agy.google_plan.default.high"
CLAUDE_BUILD = "claude.claude_plan.default.high"


def mul_goal(world: World, m: Any) -> tuple[str, str, str]:
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    gid = world.goal(m)
    t1, b1, e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    return t1, b1, e1


def test_build_offering_without_a_live_cross_verifier_is_not_used_dn24(world: World) -> None:
    world.write_routes(DN24_ROUTES)
    m = world.start()
    world.apply(m)
    # The person turns the Claude judge off: agy's builds have no judge of another model.
    world.ok(m, "offering_disable", {"offering_id": CLAUDE_VERIFY})
    m.tick()
    key = store.notice_key(NoticeKind.NO_CROSS_VERIFIER)
    notice = store.get_notice(m.conn, key)
    assert notice is not None and "교차 판정자 없음" in notice.text_ko and AGY_BUILD in notice.text_ko
    _t1, b1, _e1 = mul_goal(world, m)
    world.drive(m, lambda: bool(world.attempts(m, b1)), timeout=120)
    assert world.attempts(m, b1)[0].offering_id == CLAUDE_BUILD  # agy comes first otherwise
    world.ok(m, "offering_enable", {"offering_id": CLAUDE_VERIFY})
    m.tick()
    assert store.get_notice(m.conn, key) is None


def test_no_build_offering_left_waits_for_the_person_dn24(world: World) -> None:
    world.write_routes(DN24_ROUTES)
    m = world.start()
    world.apply(m)
    world.ok(m, "offering_disable", {"offering_id": CLAUDE_VERIFY})
    world.ok(m, "offering_disable", {"offering_id": CLAUDE_BUILD})
    t1, b1, _e1 = mul_goal(world, m)
    world.drive(m, lambda: "교차 판정자 없음" in (m.waiting_reason.get(b1) or ""), timeout=120)
    assert world.state(m, t1) is CardState.PINNED  # the test card ran: only builds wait
    assert world.attempts_by(b1) == 0
    assert b1 in m.person_waits()  # only a person turning a judge back on helps


def test_limits_and_login_waits_do_not_count_as_a_missing_cross_verifier_dn24(world: World) -> None:
    m = world.start()
    world.apply(m)  # the template routes: agy builds have only Claude alt_tier as another model
    for st in store.list_offerings(m.conn):
        m.bundles[(st.offering.limit_owner, None)] = BundleState(exhausted_until=world.clock() + 86400)
    m.tick()
    assert store.get_notice(m.conn, store.notice_key(NoticeKind.NO_CROSS_VERIFIER)) is None
    assert m.no_cross_verifier(m.offering_statuses(m.stops())) == {}
    for why in (router.disable_reason_ko(Outcome.AUTH_INVALID), "agy 로그인 필요: 다시 로그인하세요"):
        store.disable_offering(m.conn, CLAUDE_VERIFY, why)
        assert m.no_cross_verifier(m.offering_statuses(m.stops())) == {}
    store.disable_offering(m.conn, CLAUDE_VERIFY, router.disable_reason_ko(Outcome.HARNESS_DRIFT))
    assert m.no_cross_verifier(m.offering_statuses(m.stops())) == {AGY_BUILD: "build"}
