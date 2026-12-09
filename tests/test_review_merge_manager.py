"""Review fixes, merge cluster (manager level, World fakes; DESIGN §2.1, §3.1, §5, §8.5, §9.1).

R0 shared test card, R1 fresh judge then merge, R20 lost merge follow-up, R22 lock
timeouts, R23/R67/R28 e2e merge failure and unhold, R27/R66 errors in merge callbacks,
R64 orphan pin ref, R71 BUSY commit, R106 one-transaction merge failure, R107 baselines.
"""

from __future__ import annotations

import dataclasses
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest

import orch.acceptance as acc
from orch import mergeq, pipeline
from orch.gitops import Canonical, GitError, RepoLockTimeout, TreeEntry
from orch.manager import core, merging
from orch.manager.repos import kv_infra
from orch.model import CardState, GoalState, MergeStatus
from orch.store import repo as store
from test_manager_fakes import (
    CALC_WITH_MUL,
    PASS_OUT,
    RED_TEST,
    World,
    chore,
    chores_goal,
    crit,
    e2e,
    mul_cards,
    notes_e2e_test,
)
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"
SUB_TEST = "def test_sub():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"
SHARED_E2E = (
    "def test_flow():\n    from calc import mul\n    from subm import sub\n\n"
    "    assert sub(mul(2, 3), 1) == 5\n"
)


class Crash(BaseException):
    """Stands in for the process dying: no ``except Exception`` catches it."""


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def drive_through(
    world: World, m: Any, pred: Callable[[], bool], errors: tuple[type, ...], timeout: float
) -> int:
    """``world.drive`` that keeps going past injected errors raised out of a tick (the
    production loop only logs callback errors). Returns how many were raised."""
    raised = 0
    end = time.monotonic() + timeout
    while True:
        try:
            m.tick()
        except errors:
            raised += 1
        if pred():
            return raised
        if time.monotonic() > end:
            raise AssertionError("timed out; " + world.describe(m))
        world.clock.advance(world.step)
        time.sleep(0.02)


def goal_done(m: Any, gid: str) -> bool:
    return store.get_goal(m.conn, gid).state is GoalState.DONE


def merge_rows(m: Any, card_id: str) -> list[tuple[str, str]]:
    rows = m.conn.execute("SELECT id, status FROM merges WHERE card_id = ? ORDER BY rowid", (card_id,))
    return [(r[0], r[1]) for r in rows]


# ---------------------------------------------------------------------------
# R0: two build cards share a test card; one merging never carries the other's red tests


def shared_cards() -> list[dict[str, Any]]:
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "수락 테스트",
            "instructions": "tests/acceptance/a 와 b 에 테스트를 쓴다",
            "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/b/**"],
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=3)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul 구현",
            "instructions": "calc.py에 mul을 더한다",
            "owns_paths": ["calc.py"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/a/**"],
                "test_ids": ["test_mul", "test_mul_zero"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance/a", "-q", tests_min=2)],
        },
        {
            "slug": "B2",
            "kind": "build",
            "title": "sub 구현",
            "instructions": "subm.py에 sub를 쓴다",
            "owns_paths": ["subm.py"],
            "depends_on": ["B1"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/b/**"], "test_ids": ["test_sub"]},
            "done_criteria": [crit("pytest", "tests/acceptance/b", "-q", tests_min=1)],
        },
        e2e(SHARED_E2E),
    ]


def test_shared_test_card_never_puts_another_builds_tests_on_main(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [
                {
                    "do": "done",
                    "files": {
                        "tests/acceptance/a/test_mul.py": RED_TEST,
                        "tests/acceptance/b/test_sub.py": SUB_TEST,
                    },
                }
            ],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "blocked"}],
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": SHARED_E2E}}],
        }
    )
    t1, b1, b2, _e = world.add_cards(m, gid, shared_cards())
    world.drive(m, lambda: world.state(m, b1) is CardState.MERGED, timeout=120)
    files = world.main_files(m)
    assert "calc.py" in files and "def mul" in files["calc.py"]
    assert "tests/acceptance/a/test_mul.py" in files
    # B2's red test is not on main without B2's implementation (§3.1, §14 P1a).
    assert "tests/acceptance/b/test_sub.py" not in files
    world.drive(m, lambda: world.state(m, b2) is CardState.HELD, timeout=60)
    files = world.main_files(m)
    assert "tests/acceptance/b/test_sub.py" not in files and "subm.py" not in files
    assert world.state(m, t1) is CardState.PINNED  # B2 has not merged yet


# ---------------------------------------------------------------------------
# R1: main changed a context file -> one fresh judge on the candidate, then the merge


def _move_main(m: Any, path: str, text: str) -> None:
    c = m.canonical("R1")
    with c.lock():
        old = c.rev_parse("refs/heads/main")
        entries = dict(c.ls_tree(c.tree_of(old)))
        blob = c.run(["hash-object", "-w", "--stdin"], input=text.encode()).stdout.strip().decode()
        entries[path] = TreeEntry("100644", "blob", blob)
        new = c.commit_tree(c.write_tree(entries), [old], "other merge touching ctx")
        assert c.update_ref_cas("refs/heads/main", new, old)


def test_fresh_judge_on_the_candidate_is_reused_for_the_merge(world: World) -> None:
    m = world.start()
    card = chore("CH1")
    card["context_files"] = ["docs/ctx.md"]
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}],
            "C00002": [{"do": "done", "files": {"tests/e2e/test_flow.py": notes_e2e_test("CH1")}}],
        }
    )
    world.apply(m)
    gid = world.goal(m)
    _move_main(m, "docs/ctx.md", "old context\n")  # DN-14: a context file main has
    cid, _eid = world.add_cards(m, gid, [card, e2e(notes_e2e_test("CH1"))])
    world.drive(m, lambda: bool(world.attempts(m, cid)), timeout=60)
    _move_main(m, "docs/ctx.md", "new context\n")
    world.drive(
        m,
        lambda: world.state(m, cid) is CardState.MERGED or len(world.judge.calls) >= 6,
        timeout=150,
    )
    assert world.state(m, cid) is CardState.MERGED
    verdicts = m.conn.execute("SELECT verdict FROM verdicts WHERE card_id = ?", (cid,)).fetchall()
    # The attempt's PASS, then one PASS on the candidate SHA (§9.1 item 3); no loop.
    assert [v[0] for v in verdicts] == ["PASS", "PASS"]
    assert [s for _, s in merge_rows(m, cid)] == ["failed", "merged"]
    world.drive(m, lambda: goal_done(m, gid), timeout=120)


# ---------------------------------------------------------------------------
# R20: the merge was recorded but its follow-up (_after_merged) was lost


@pytest.mark.parametrize("target", ["C00002", "C00003"])
def test_lost_merge_follow_up_is_settled_after_restart(world: World, target: str) -> None:
    real = core.Manager._after_merged
    skipped = [False]

    def lost(self: Any, card: Any) -> None:
        if card.id == target and not skipped[0]:
            skipped[0] = True  # the process dies here: the MERGED record is already committed
            return
        real(self, card)

    core.Manager._after_merged = lost  # type: ignore[method-assign]
    try:
        m = world.start()
        world.apply(m)
        gid = world.goal(m)
        world.behave(
            {
                "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
                "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
                "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
            }
        )
        world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
        world.drive(m, lambda: skipped[0], timeout=120)
        m.shutdown(timeout=30)
    finally:
        core.Manager._after_merged = real  # type: ignore[method-assign]
    m2 = world.start()
    world.drive(m2, lambda: goal_done(m2, gid), timeout=120)
    assert {c.state for c in store.list_cards(m2.conn)} == {CardState.MERGED}


# ---------------------------------------------------------------------------
# R22: a busy repository lock is "try again", not a repeated infra failure


@pytest.mark.parametrize("where", ["candidate", "recheck"])
def test_repo_lock_timeouts_do_not_hold_the_card(
    world: World, monkeypatch: pytest.MonkeyPatch, where: str
) -> None:
    fired = {"n": 0}
    real_build = mergeq.build_candidate
    real_checks = pipeline.run_checks

    def build(canonical: Any, *, card: Any, **kw: Any) -> Any:
        if where == "candidate" and fired["n"] < 4:
            fired["n"] += 1
            raise RepoLockTimeout("repository lock busy (simulated)")
        return real_build(canonical, card=card, **kw)

    def checks(canonical: Any, *, card: Any, phase: str = "attempt", **kw: Any) -> Any:
        if where == "recheck" and phase == "merge" and not card.spec.end_to_end and fired["n"] < 4:
            fired["n"] += 1
            raise RepoLockTimeout("repository lock busy (simulated)")
        return real_checks(canonical, card=card, phase=phase, **kw)

    monkeypatch.setattr(mergeq, "build_candidate", build)
    monkeypatch.setattr(merging.pipeline, "run_checks", checks)
    # DN-13 would reuse the attempt's PASS (main did not move): make the recheck run.
    monkeypatch.setattr(core.Manager, "reusable_check", lambda self, card, job, cand: None)
    m = world.start()
    gid, (cid, _eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) in (CardState.MERGED, CardState.HELD), timeout=150)
    assert fired["n"] == 4
    assert world.state(m, cid) is CardState.MERGED, world.card(m, cid).hold_reason
    assert int(store.kv_get(m.conn, kv_infra(cid), 0) or 0) == 0
    world.drive(m, lambda: goal_done(m, gid), timeout=120)


# ---------------------------------------------------------------------------
# R23 / R67 / R28: the e2e card's merge fails -> held (no new attempt); unhold merges it


@pytest.mark.parametrize("how", ["recheck", "candidate"])
def test_e2e_merge_failure_holds_and_unhold_merges(
    world: World, monkeypatch: pytest.MonkeyPatch, how: str
) -> None:
    fired = {"n": 0}
    real_checks = pipeline.run_checks
    real_e2e = mergeq.build_e2e_candidate

    def checks(canonical: Any, *, card: Any, phase: str = "attempt", **kw: Any) -> Any:
        rep = real_checks(canonical, card=card, phase=phase, **kw)
        if how == "recheck" and phase == "merge" and card.spec.end_to_end and fired["n"] == 0 and rep.ok:
            fired["n"] += 1
            f = pipeline.Failure(stage=pipeline.Stage.FULL_TEST, code="full_test", detail_ko="flaky")
            return dataclasses.replace(rep, ok=False, stage=pipeline.Stage.FULL_TEST, failures=(f,))
        return rep

    def build_e2e(*a: Any, **kw: Any) -> Any:
        if how == "candidate" and fired["n"] == 0:
            fired["n"] += 1
            raise ValueError("candidate could not be built (simulated)")
        return real_e2e(*a, **kw)

    monkeypatch.setattr(merging.pipeline, "run_checks", checks)
    monkeypatch.setattr(mergeq, "build_e2e_candidate", build_e2e)
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, eid) in (CardState.HELD, CardState.MERGED), timeout=180)
    card = world.card(m, eid)
    assert fired["n"] == 1 and card.state is CardState.HELD
    assert world.state(m, cid) is CardState.MERGED
    assert len(world.attempts(m, eid)) == 1  # no rework attempt that could never pass its red check
    args: dict[str, Any] = {"target": eid}
    if how == "recheck":
        assert merging.E2E_HOLD_KO in (card.hold_reason or "")
        # DN-02: a card-problem hold with nothing changed is released only when forced.
        refused = world.op(m, "unhold", args, verified=True)
        assert not refused.ok and refused.error.code == "conflict"
        args = {**args, "force": True, "note": "flaky full test"}
    world.ok(m, "unhold", args, verified=True)
    assert world.state(m, eid) in (CardState.PINNED, CardState.QUEUED)
    world.drive(m, lambda: goal_done(m, gid), timeout=120)
    assert world.state(m, eid) is CardState.MERGED and len(world.attempts(m, eid)) == 1
    assert "tests/e2e/test_flow.py" in world.main_files(m)


# ---------------------------------------------------------------------------
# R27 / R66: an error inside a merge callback never stops the repo's queue


@pytest.mark.parametrize("fault", ["integrity", "cas_then_read"])
def test_git_error_in_a_merge_callback_does_not_wedge_the_queue(
    world: World, monkeypatch: pytest.MonkeyPatch, fault: str
) -> None:
    st = {"armed": False, "fired": 0, "fail_read": False}
    real_integrity = Canonical.check_integrity
    real_cas = Canonical.update_ref_cas
    real_ref = Canonical.ref_value

    def integrity(self: Any, baseline: Any) -> Any:
        if fault == "integrity" and st["armed"] and st["fired"] == 0:
            st["fired"] += 1
            raise GitError(["git", "for-each-ref"], -9, b"", "timeout (simulated)")
        return real_integrity(self, baseline)

    def cas(self: Any, ref: str, new: str, old: Any) -> bool:
        if fault == "cas_then_read" and st["armed"] and st["fired"] == 0 and ref == "refs/heads/main":
            st["fired"] += 1
            real_cas(self, ref, new, old)  # main moved, but the call reports an error
            st["fail_read"] = True
            raise GitError(["git", "update-ref"], -9, b"", "timeout (simulated)")
        return real_cas(self, ref, new, old)

    def ref_value(self: Any, ref: str) -> Any:
        if st["fail_read"] and ref == "refs/heads/main":
            st["fail_read"] = False
            raise GitError(["git", "rev-parse"], -9, b"", "timeout (simulated)")
        return real_ref(self, ref)

    monkeypatch.setattr(Canonical, "check_integrity", integrity)
    monkeypatch.setattr(Canonical, "update_ref_cas", cas)
    monkeypatch.setattr(Canonical, "ref_value", ref_value)
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1")
    st["armed"] = True
    raised = drive_through(world, m, lambda: goal_done(m, gid), (GitError,), timeout=180)
    assert st["fired"] == 1 and raised == 1
    assert world.state(m, cid) is CardState.MERGED and world.state(m, eid) is CardState.MERGED
    assert m.merging == {} and not any(v == "merge" for v in m.busy.values())


# ---------------------------------------------------------------------------
# R64: a pin ref the DB never recorded (crash) is dropped at restart, so the card can pin again


def test_unrecorded_pin_ref_is_dropped_at_restart(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    pinned = threading.Event()
    real_pin = acc.pin

    def pin_then_crash(*a: Any, **kw: Any) -> Any:
        p = real_pin(*a, **kw)
        # Only the mul acceptance card "dies" here: the end-to-end card is a test card too
        # and may pin first on a fast host, which would leave t1 unpinned.
        if kw.get("card_id") == "C00001":
            pinned.set()  # from here on the process is "dead": the main thread never sees it
        return p

    monkeypatch.setattr(acc, "pin", pin_then_crash)
    m1 = world.start()
    real_post = m1.post
    m1.post = lambda cb: None if pinned.is_set() else real_post(cb)  # type: ignore[method-assign]
    world.apply(m1)
    gid = world.goal(m1)
    world.behave(
        {
            "C00001": [
                {"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}},
                {"do": "done", "files": {"tests/acceptance/test_mul.py": "# reworked\n" + RED_TEST}},
            ],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    conditional = {
        "verdict": "PASS_CONDITIONAL",
        "findings": [{"text": "add a docstring", "severity": "low"}],
        "repro_tests": [],
    }
    world.judge.verdicts["mul 수락 테스트"] = [PASS_OUT, conditional, PASS_OUT]
    t1, _b1, _e1 = world.add_cards(m1, gid, [*mul_cards(), e2e(MUL_E2E)])
    assert t1 == "C00001"  # pin_then_crash keys on this id
    world.drive(m1, pinned.is_set, timeout=90)
    world.drive(m1, lambda: m1.live_threads() == 0, timeout=30, step=0)
    ref = "refs/orch/acceptance/" + t1
    assert m1.canonical("R1").ref_value(ref) is not None and world.card(m1, t1).acceptance_ref is None
    m1.shutdown(timeout=10)
    monkeypatch.setattr(acc, "pin", real_pin)

    m2 = world.start()  # recovery drops the unrecorded ref
    assert m2.canonical("R1").ref_value(ref) is None
    world.drive(m2, lambda: world.state(m2, t1) in (CardState.HELD, CardState.PINNED), timeout=240)
    card = world.card(m2, t1)
    assert card.state is CardState.PINNED, card.hold_reason
    assert card.acceptance_ref == ref and m2.canonical("R1").ref_value(ref) is not None
    world.drive(m2, lambda: goal_done(m2, gid), timeout=180)


# ---------------------------------------------------------------------------
# R71: a busy lock at commit time retries the commit, not the candidate build and R2 recheck


def test_busy_commit_keeps_the_checked_candidate(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    counts = {"build": 0, "recheck": 0, "busy": 0}
    real_build = mergeq.build_candidate
    real_checks = pipeline.run_checks
    real_commit = mergeq.commit_merge

    def build(canonical: Any, *, card: Any, **kw: Any) -> Any:
        if card.id == "C00001":
            counts["build"] += 1
        return real_build(canonical, card=card, **kw)

    def checks(canonical: Any, *, card: Any, phase: str = "attempt", **kw: Any) -> Any:
        if phase == "merge" and card.id == "C00001":
            counts["recheck"] += 1
        return real_checks(canonical, card=card, phase=phase, **kw)

    def commit(conn: Any, canonical: Any, *, merge_id: str, candidate: Any, **kw: Any) -> Any:
        if candidate.card_id == "C00001" and counts["busy"] < 2:
            counts["busy"] += 1
            row = store.get_merge(conn, merge_id)
            return mergeq._outcome(row, mergeq.OutcomeKind.BUSY, row.status, None, "busy (simulated)")
        return real_commit(conn, canonical, merge_id=merge_id, candidate=candidate, **kw)

    monkeypatch.setattr(mergeq, "build_candidate", build)
    monkeypatch.setattr(merging.pipeline, "run_checks", checks)
    monkeypatch.setattr(mergeq, "commit_merge", commit)
    m = world.start()
    gid, (cid, _eid) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=150)
    # DN-13: main did not move, so the attempt's PASS is reused instead of an R2 recheck;
    # the busy commits retried the same checked candidate either way.
    assert counts == {"build": 1, "recheck": 0, "busy": 2}
    assert [e["subjects"]["card"] for e in world.events(m, "recheck_reused")].count(cid) == 1
    world.drive(m, lambda: goal_done(m, gid), timeout=120)


# ---------------------------------------------------------------------------
# R106: the FAILED merge row and the card's hold are written together


def test_merge_failure_row_and_hold_are_one_transaction(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    real_e2e = mergeq.build_e2e_candidate
    real_hold = store.hold_card
    st = {"e2e": 0, "crashed": False}

    def build_e2e(*a: Any, **kw: Any) -> Any:
        if st["e2e"] == 0:
            st["e2e"] += 1
            raise ValueError("candidate could not be built (simulated)")
        return real_e2e(*a, **kw)

    def hold(conn: Any, card_id: str, reason: str, **kw: Any) -> bool:
        if not st["crashed"]:
            st["crashed"] = True
            raise Crash()  # the process dies between the FAILED row and the hold
        return real_hold(conn, card_id, reason, **kw)

    monkeypatch.setattr(mergeq, "build_e2e_candidate", build_e2e)
    monkeypatch.setattr(store, "hold_card", hold)
    m = world.start()
    gid, (_cid, eid) = world.ready(m, "CH1")
    with pytest.raises(Crash):
        world.drive(m, lambda: False, timeout=180)
    # Nothing of the failure was recorded: the row is still queued, the card still MERGING.
    assert [s for _, s in merge_rows(m, eid)] == [MergeStatus.QUEUED.value]
    assert world.state(m, eid) is CardState.MERGING
    m.shutdown(timeout=30)
    m2 = world.start()  # restart: the card is queued again, not sent to READY for a new attempt
    assert world.state(m2, eid) is CardState.QUEUED
    world.drive(m2, lambda: goal_done(m2, gid), timeout=120)
    assert len(world.attempts(m2, eid)) == 1


# ---------------------------------------------------------------------------
# R107: the per-repo full-test baseline cache stays bounded


def test_baseline_cache_is_bounded(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(merging, "BASELINE_CACHE_MAX", 2)
    m = world.start()
    cards, plan = chores_goal("CH1", "CH2", "CH3", "CH4")
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    world.add_cards(m, gid, cards)
    world.drive(m, lambda: goal_done(m, gid), timeout=240)
    assert len(m.baselines["R1"]) <= 3
