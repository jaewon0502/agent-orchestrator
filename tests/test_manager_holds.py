"""Holds and merges enforced by code: a FAILed change is counted before R2 and the judge
(DN-01), an unchanged card-problem hold is not released (DN-02), retry state survives a
restart (DN-07), only the struck card or a covering build restarts a streak (DN-30), a merge
conflict hands its facts on (DN-31) and a candidate already on main closes without a
commit (DN-35).

World fakes only (tests/test_manager_fakes.py): fake CLIs, a fake judge run, local R2.
"""

from __future__ import annotations

import dataclasses
import time
from pathlib import Path
from typing import Any

import pytest

from orch import handoff
from orch.cli.commands import build_parser
from orch.gitops import FILE_MODE, TreeEntry
from orch.human import render
from orch.human.protocol import ErrorCode, Op, ProtocolError, describe_ko, validate_args
from orch.manager.checking import SAME_AS_FAIL_KO
from orch.manager.repos import kv_handoff
from orch.model import Acceptance, CardKind, CardState, HoldKind
from orch.store import repo as store
from test_manager_fakes import FAIL_OUT, PASS_OUT, World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)
from test_review_judge_manager import SONNET_CHORE_OPUS_VERIFY, DriftedAliasJudge, verdict_rows

MAIN = "refs/heads/main"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def land_on_main(m: Any, files: dict[str, str]) -> str:
    """Another change reaches canonical main (as a person's earlier merge would)."""
    c = m.canonical("R1")
    with c.lock():
        old = c.rev_parse(MAIN)
        entries = dict(c.ls_tree(c.tree_of(old)))
        for path, text in files.items():
            oid = c.run(["hash-object", "-w", "--stdin"], input=text.encode()).stdout.decode().strip()
            entries[path] = TreeEntry(FILE_MODE, "blob", oid)
        new = c.commit_tree(c.write_tree(entries), [old], "other")
        assert c.update_ref_cas(MAIN, new, old)
    return new


def tick_for(world: World, m: Any, seconds: float, step: float) -> None:
    end = world.clock() + seconds
    while world.clock() < end:
        m.tick()
        world.clock.advance(step)
        time.sleep(0.01)


def chore_judge_calls(world: World) -> int:
    return world.judge._used.get("문서 CH1", 0)


# --------------------------------------------------------------------------- DN-01


def test_a_change_a_judge_failed_is_counted_before_checks_and_judge(world: World) -> None:
    """The same content after a FAIL is struck at the check stage: one judge run in all
    (it used to take a PASS, a merge candidate and a BLOCKED_FAIL per attempt)."""
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    done = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [done]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=90)
    assert chore_judge_calls(world) == 1
    atts = world.attempts(m, cid)
    assert len(atts) == 3 and len({a.content_id for a in atts}) == 1 and atts[0].content_id
    assert all(a.size_actual is not None for a in atts)  # DN-40 without an R2 job too
    reasons = [s.reason or "" for s in store.open_strikes(m.conn, world.card(m, cid).lineage_id)]
    assert reasons[0] == "판정 FAIL" and all(SAME_AS_FAIL_KO in r for r in reasons[1:])
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["last_outcome"]["outcome"] == "verifier_fail" and h["last_verdict"]["verdict"] == "FAIL"
    assert not store.list_queued_merges(m.conn, "R1")
    assert "notes/CH1/a.txt" not in world.main_files(m)


def test_a_blocked_attempt_with_a_failed_change_is_checked_and_held_not_struck(world: World) -> None:
    """DN-17 (b), owner 2026-12-07, wins over the DN-01 shortcut: a blocked attempt whose
    change a judge already FAILed still gets its checks and is held with the report; it is
    never struck or judged."""
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    files = {"notes/CH1/a.txt": "work\n"}
    done = {"do": "done", "files": files}
    half = {"do": "blocked", "files": files}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [done, half]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=90)
    assert chore_judge_calls(world) == 1
    first, second = world.attempts(m, cid)
    assert first.content_id and second.content_id == first.content_id  # the same change
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED
    assert hold.facts["checks"] == "pass" and hold.facts["check_report"]
    reasons = [s.reason or "" for s in store.open_strikes(m.conn, world.card(m, cid).lineage_id)]
    assert reasons == ["판정 FAIL"]


def test_a_blocked_attempt_whose_checks_cannot_finish_is_held_with_its_work(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    """DN-17 (b): a manager error in the checks of a blocked attempt holds it (BLOCKED) with
    the resume seed and handoff; it is never sent back to READY for a fresh paid run."""
    from orch import pipeline
    from orch.manager.schedule import kv_resume

    real = pipeline.run_checks

    def boom(*a: Any, **kw: Any) -> Any:
        if kw["card"].id == "C00001":
            raise RuntimeError("manager-side bug")
        return real(*a, **kw)

    monkeypatch.setattr(pipeline, "run_checks", boom)
    m = world.start()
    half = {"do": "blocked", "files": {"notes/CH1/a.txt": "work\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [half, "nochange"]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=90)
    (att,) = world.attempts(m, cid)  # no second, paid attempt from scratch
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED and hold.facts["checks"] == "error"
    assert (hold.reason or "").startswith("blocked:")
    seed = store.kv_get(m.conn, kv_resume(cid))
    assert seed is not None and seed["tree"] == att.result_tree
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h is not None and h[handoff.HANDOFF_BLOCKED_REASON]


def test_a_blocked_attempt_whose_r2_retries_run_out_is_held_blocked(world: World) -> None:
    """DN-17 (b): the R2 retries of a blocked attempt's checks end in a BLOCKED hold with
    the resume seed (not an INFRA hold whose unhold restarts from the base tree)."""
    from orch.manager.schedule import kv_resume
    from orch.runners.base import R2Job, R2Result
    from r2_local import LocalR2Backend

    class OneCardDown(LocalR2Backend):
        def run(self, job: R2Job) -> R2Result:
            if job.job_id.startswith("A1"):  # only C00001's attempt: the breaker stays closed
                return R2Result(
                    job_id=job.job_id, results=(), infra_error="R2 장소가 제때 응답하지 않았습니다"
                )
            return super().run(job)

    r2 = OneCardDown()
    m = world.start(r2_factory=lambda host: r2)
    half = {"do": "blocked", "files": {"notes/CH1/a.txt": "work\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [half, "nochange"]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=120, step=600)
    (att,) = world.attempts(m, cid)
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED and hold.facts["checks"] == "infra"
    seed = store.kv_get(m.conn, kv_resume(cid))
    assert seed is not None and seed["tree"] == att.result_tree


def test_a_same_model_skip_survives_a_restart(world: World) -> None:
    """After a restart the offering that was served the build's model is not paid again for
    the same candidate: the skip comes back from the verdict row (DN-01)."""
    world.judge = DriftedAliasJudge()
    world.write_routes(SONNET_CHORE_OPUS_VERIFY)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: bool(verdict_rows(m, cid)), timeout=90)
    world.settle(m)
    m.shutdown(timeout=30)
    m2 = world.start()
    tick_for(world, m2, 3600, 60.0)
    world.settle(m2)
    assert verdict_rows(m2, cid) == [("PASS", "same_model_fresh")]
    assert world.state(m2, cid) is CardState.JUDGING


# --------------------------------------------------------------------------- DN-02


def test_an_unchanged_card_problem_hold_is_not_released(world: World) -> None:
    m = world.start()
    gid, (cid, _e) = world.ready(m, "CH1")
    card = world.card(m, cid)
    assert m.hold_one(card, "카드가 고칠 수 없는 경로를 요구합니다", kind=HoldKind.CARD_PROBLEM)
    hold = store.card_hold(m.conn, cid)
    c = m.canonical("R1")
    assert hold is not None and hold.fingerprint is not None
    assert hold.fingerprint.base_tree == c.tree_of(c.rev_parse(MAIN))
    assert hold.fingerprint.spec_sha256 == store.card_spec_sha256(card.spec)
    assert hold.fingerprint.policy_hash == store.latest_policy_snapshot(m.conn).hash

    refused = world.op(m, "unhold", {"target": cid}, verified=True)
    assert not refused.ok and refused.error.code == ErrorCode.CONFLICT.value
    assert (
        "바뀐 것이 없어" in refused.error.message_ko and f"orch goal cancel {gid}" in refused.error.message_ko
    )
    assert world.state(m, cid) is CardState.HELD
    no_note = world.op(m, "unhold", {"target": cid, "force": True}, verified=True)
    assert not no_note.ok and no_note.error.code == ErrorCode.BAD_REQUEST.value

    # The board offers the goal cancel next to the unhold.
    view = render.load_top_view(m.conn, now=world.clock())
    d = next(d for d in view.decisions if d.target_id == cid)
    assert d.hold_kind == HoldKind.CARD_PROBLEM.value and d.goal_id == gid
    rows = [(t.kind, t.op, t.args) for t in render.todo_items(view)]
    assert ("unhold", Op.UNHOLD.value, {"target": cid}) in rows
    assert ("goal_cancel", Op.GOAL_CANCEL.value, {"goal_id": gid}) in rows

    # Forced, with a note: released, and the event says so.
    world.ok(m, "unhold", {"target": cid, "force": True, "note": "R2 이미지를 손봤음"}, verified=True)
    assert world.state(m, cid) is not CardState.HELD
    ev = world.events(m, "unheld")[-1]
    assert ev["payload"]["force"] is True and ev["level"] == "warn"


def test_a_card_problem_hold_is_released_once_something_changed(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    assert m.hold_one(world.card(m, cid), "카드 문제", kind=HoldKind.CARD_PROBLEM)
    land_on_main(m, {"docs/other.md": "main moved\n"})
    world.ok(m, "unhold", {"target": cid}, verified=True)
    ev = world.events(m, "unheld")[-1]
    assert ev["payload"]["cards"] == [cid] and "force" not in ev["payload"]


def test_an_image_rebuilt_under_the_same_tag_releases_a_card_problem_hold(world: World) -> None:
    """DN-02: the fingerprint holds the image id a readiness check saw, not the tag."""
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    store.record_r2_preflight(m.conn, "docker_local", ok=True, image_id="sha256:" + "a" * 64)
    assert m.hold_one(world.card(m, cid), "고정 테스트가 main에서 실패", kind=HoldKind.CARD_PROBLEM)
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.fingerprint is not None
    assert ("docker_local", "sha256:" + "a" * 64) in [tuple(x) for x in hold.fingerprint.r2_images]
    refused = world.op(m, "unhold", {"target": cid}, verified=True)
    assert not refused.ok and "준비 확인을 다시" in refused.error.message_ko
    # Same tag, new image: the next readiness check records the new id.
    store.record_r2_preflight(m.conn, "docker_local", ok=True, image_id="sha256:" + "b" * 64)
    world.ok(m, "unhold", {"target": cid}, verified=True)
    assert world.state(m, cid) is not CardState.HELD


def test_other_hold_kinds_and_old_holds_are_released_as_before(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    assert m.hold_one(world.card(m, cid), "blocked: missing_env", kind=HoldKind.BLOCKED)
    world.ok(m, "unhold", {"target": cid}, verified=True)
    # A card-problem hold recorded without a fingerprint (before DN-02) is never refused.
    assert store.hold_card(m.conn, cid, "옛 보류", kind=HoldKind.CARD_PROBLEM, now=world.clock())
    world.ok(m, "unhold", {"target": cid}, verified=True)


def test_unhold_force_is_a_checked_flag() -> None:
    with pytest.raises(ProtocolError):
        validate_args(Op.UNHOLD, {"target": "C00001", "force": "yes"})
    args = validate_args(Op.UNHOLD, {"target": "C00001", "force": True, "note": "왜"})
    assert args["force"] is True and "강제" in describe_ko(Op.UNHOLD, args)
    assert "force" not in validate_args(Op.UNHOLD, {"target": "C00001"})
    ns = build_parser().parse_args(["unhold", "C00001", "--force", "--note", "왜"])
    assert ns.force is True and ns.note == "왜"


# --------------------------------------------------------------------------- DN-07


def test_retry_state_and_judge_exclusions_survive_a_restart(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    m._retry_for(cid).blocked_vendors.add("openai")
    m._persist_retry(cid)
    until = m.infra_backoff(cid, 1)
    m._exclude_judge(cid, "agy.google_plan.default.high")
    m.shutdown(timeout=30)

    m2 = world.start()
    rs = m2._retry_states()[cid]
    assert rs.blocked_vendors == {"openai"} and rs.not_before == until
    assert "agy.google_plan.default.high" in m2.judge_excluded[cid]
    m2.shutdown(timeout=30)

    # Long after: the backoff and the exclusion ended, the vendor block stays.
    world.clock.advance(24 * 3600)
    m3 = world.start()
    rs = m3._retry_states()[cid]
    assert rs.blocked_vendors == {"openai"} and rs.not_before == 0.0 and cid not in m3.judge_excluded
    rec = store.get_card_retry(m3.conn, cid)
    assert rec is not None and rec.judge_excluded == {} and rec.not_before == 0.0

    # Merged: the stored state goes.
    world.drive(m3, lambda: world.state(m3, cid) is CardState.MERGED, timeout=90)
    assert store.get_card_retry(m3.conn, cid) is None and cid not in m3._retry_states()


def test_goal_cancel_clears_the_stored_retry_state(world: World) -> None:
    m = world.start()
    gid, (cid, _e) = world.ready(m, "CH1")
    m._retry_for(cid).blocked_vendors.add("openai")
    m._persist_retry(cid)
    world.ok(m, "goal_cancel", {"goal_id": gid})
    assert store.get_card_retry(m.conn, cid) is None


# --------------------------------------------------------------------------- DN-30


def test_only_the_struck_card_or_a_covering_build_restarts_a_streak(world: World) -> None:
    m = world.start()
    _, (c1, c2, _e) = world.ready(m, "CH1", "CH2")
    card1, card2 = world.card(m, c1), world.card(m, c2)
    lin = card1.lineage_id
    sibling = dataclasses.replace(card2, lineage_id=lin)  # an easy sibling of the same lineage

    def strikes() -> int:
        return len(store.open_strikes(m.conn, lin))

    store.add_strike(m.conn, lin, card_id=c1, now=world.clock())
    assert not m.reset_strikes_for(sibling) and strikes() == 1
    assert m.reset_strikes_for(card1) and strikes() == 0

    # A plan card restarts nothing, not even its own strikes (§9.3).
    plan = dataclasses.replace(card1, spec=dataclasses.replace(card1.spec, kind=CardKind.PLAN))
    store.add_strike(m.conn, lin, card_id=c1, now=world.clock())
    assert not m.reset_strikes_for(plan) and strikes() == 1
    m.reset_strikes_for(card1)

    # A build card restarts a strike only when its acceptance test ids cover the struck ones.
    store.add_strike(m.conn, lin, card_id=c2, test_ids=("test_mul",), now=world.clock())
    acc = Acceptance(card=c2, paths=("tests/acceptance/**",), test_ids=("test_div",))
    build = dataclasses.replace(
        card1, spec=dataclasses.replace(card1.spec, kind=CardKind.BUILD, acceptance=acc)
    )
    assert not m.reset_strikes_for(build) and strikes() == 1
    covering = dataclasses.replace(
        build,
        spec=dataclasses.replace(
            build.spec, acceptance=dataclasses.replace(acc, test_ids=("test_mul", "test_mul_zero"))
        ),
    )
    assert m.reset_strikes_for(covering) and strikes() == 0

    # A strike counted before DB schema 3 (no card recorded) is restarted by any card.
    store.add_strike(m.conn, lin, now=world.clock())
    assert m.reset_strikes_for(sibling) and strikes() == 0


def test_a_merge_clears_its_own_strikes_and_those_no_card_can_answer_any_more(world: World) -> None:
    """DN-30: a merge clears the strikes it answers even when a sibling's stay open, and a
    strike of a merged or cancelled card is answered by the next merge in the lineage."""
    m = world.start()
    _, (c1, c2, _e) = world.ready(m, "CH1", "CH2")
    card1, card2 = world.card(m, c1), world.card(m, c2)
    lin = card1.lineage_id
    sibling = dataclasses.replace(card2, lineage_id=lin)
    store.add_strike(m.conn, lin, card_id=c1, reason="c1", now=world.clock())
    store.add_strike(m.conn, lin, card_id=c2, reason="c2", now=world.clock())
    assert not m.reset_strikes_for(card1)  # c2's strike stays open ...
    assert [s.reason for s in store.open_strikes(m.conn, lin)] == ["c2"]
    assert store.get_lineage(m.conn, lin).strikes == 1  # ... and the counter matches the rows

    # c2 is cancelled with its strike open: the next card's merge answers it.
    m.set_card_state(card2, CardState.CANCELLED, reason="test")
    assert m.reset_strikes_for(card1)
    assert store.open_strikes(m.conn, lin) == [] and store.get_lineage(m.conn, lin).strikes == 0
    assert not m.reset_strikes_for(sibling)  # nothing open: nothing to restart


def test_a_merge_does_not_restart_a_streak_another_card_got(world: World) -> None:
    m = world.start()
    _, (c1, c2, _e) = world.ready(m, "CH1", "CH2")
    lin = world.card(m, c1).lineage_id
    store.add_strike(m.conn, lin, card_id=c2, reason="형제의 실패", now=world.clock())
    # c2 stays live (a merged or cancelled card's strike is answered by any merge).
    assert m.hold_one(world.card(m, c2), "멈춤", kind=HoldKind.BLOCKED)
    world.drive(m, lambda: world.state(m, c1) is CardState.MERGED, timeout=90)
    left = store.open_strikes(m.conn, lin)
    assert [s.reason for s in left] == ["형제의 실패"]
    assert store.get_lineage(m.conn, lin).strikes == 1


# --------------------------------------------------------------------------- DN-31


def test_a_merge_conflict_hands_over_its_paths_and_drops_the_old_fail(world: World) -> None:
    """FAIL -> PASS -> conflict: the next attempt hears about the conflict, not the first FAIL."""
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    plan = [{"do": "done", "files": {"notes/CH1/a.txt": f"v{i}\n"}} for i in (1, 2, 3)]
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": plan})
    m._dispatch_merges = lambda: None  # hold the merge until main moved
    world.drive(m, lambda: world.state(m, cid) is CardState.QUEUED, timeout=90)
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["last_verdict"] is None  # the PASS made the FAIL stale
    land_on_main(m, {"notes/CH1/a.txt": "someone else\n"})
    del m._dispatch_merges
    world.drive(m, lambda: bool(world.events(m, "merge_conflict")), timeout=90)
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["last_outcome"]["outcome"] == "merge_conflict" and h["last_verdict"] is None
    mc = h[handoff.HANDOFF_MERGE_CONFLICT]
    assert mc["paths"] == ["notes/CH1/a.txt"] and "+v2" in mc["diff"] and mc["judged_tree"]
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120)
    assert world.main_files(m)["notes/CH1/a.txt"] == "v3\n"
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert handoff.HANDOFF_MERGE_CONFLICT not in h  # stale once merged


# --------------------------------------------------------------------------- DN-35


def test_a_candidate_already_on_main_closes_without_a_commit(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    m._dispatch_merges = lambda: None  # hold the merge until main moved
    world.drive(m, lambda: world.state(m, cid) is CardState.QUEUED, timeout=90)
    lin = world.card(m, cid).lineage_id
    store.add_strike(m.conn, lin, card_id=cid, reason="앞선 실패", now=world.clock())
    main = land_on_main(m, {"notes/CH1/a.txt": "work\n"})
    del m._dispatch_merges
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    assert m.canonical("R1").rev_parse(MAIN) == main  # main did not move
    ev = next(e for e in world.events(m, "merged") if e["subjects"].get("card") == cid)
    assert ev["payload"]["already_in_main"] is True and ev["payload"]["commit"] == main
    assert store.open_strikes(m.conn, lin) == []  # its own strike, reset by DN-30's rule
