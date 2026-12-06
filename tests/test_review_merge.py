"""Review fixes, merge cluster (unit level): mergeq, store, acceptance and cards intake.

R0 (shared test card), R1 (fresh PASS reused), R28 (unhold a pinned card), R29 (orphan
test card), R78 (FAIL pinned across a lineage). Manager-level tests are in
tests/test_review_merge_manager.py.
"""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path

import pytest

from orch import acceptance, ids, mergeq
from orch.cards import intake, parse_cards
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import Git
from orch.model import Acceptance, Card, CardKind, CardState, Diversity, Size, Verdict, VerdictValue
from orch.store import repo as store
from test_cards import GOAL, Issuer, base_file, codes, text
from test_mergeq import SEARCH, T0, Build, World


@pytest.fixture
def w(tmp_path: Path):
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    world = World(tmp_path, Git(cfg))
    yield world
    world.conn.close()


A_GLOB = "tests/acceptance/a/**"
B_GLOB = "tests/acceptance/b/**"
A_FILE = "tests/acceptance/a/test_mul.py"
B_FILE = "tests/acceptance/b/test_sub.py"
RED = b"def test_x():\n    from src.nothing import x\n    assert x()\n"


def _shared_build(w: World, *, glob: str, files: dict[str, bytes]) -> tuple[Card, Build]:
    """A build card using only ``glob`` of a test card that pins both a/** and b/**."""
    t = w.test_card(globs=(A_GLOB, B_GLOB))
    acc = Acceptance(card=t.id, paths=(glob,), test_ids=("test_x",))
    b = w.card(CardKind.BUILD, acceptance=acc)
    job = Build(w, b, files, acc_files={A_FILE: RED, B_FILE: RED}, globs=(A_GLOB, B_GLOB))
    return b, job


def _candidate(job: Build, own: tuple[str, ...], **kw: object) -> mergeq.Candidate:
    return mergeq.build_candidate(
        job.w.canonical,
        card=job.w.get(job.card.id),
        base_commit=job.base,
        start_tree=job.start,
        result_tree=job.result,
        acceptance_globs=job.globs,
        own_globs=own,
        verdict_id=job.verdict_id,
        attempt_id=job.attempt_id,
        now=T0 + 10,
        **kw,  # type: ignore[arg-type]
    )


# ---------------------------------------------------------------------------
# R0: a build card merges only its own acceptance tests of a shared test card


def test_shared_test_card_build_merges_only_its_own_tests(w: World) -> None:
    b, job = _shared_build(w, glob=A_GLOB, files=SEARCH)
    cand = _candidate(job, (A_GLOB,))
    assert cand.ok and not cand.empty
    files = w.files(cand.commit or "")
    assert A_FILE in files and "src/search.py" in files
    # The other build card's red test stays off main until that build merges.
    assert B_FILE not in files
    # patch-id still leaves all of AP(T) out, as at verdict time.
    assert cand.patch_id == job.patch_id
    reuse = mergeq.reuse_decision(w.conn, card=w.get(b.id), candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.REUSE
    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED
    assert B_FILE not in w.files(w.main())


def test_shared_test_card_keeps_main_side_of_other_tests(w: World) -> None:
    b, job = _shared_build(w, glob=A_GLOB, files=SEARCH)
    # The other build card merged first: main holds its tests (pinned bytes).
    w.advance_main({B_FILE: RED, "src/sub.py": b"def x():\n    return 1\n"})
    cand = _candidate(job, (A_GLOB,))
    assert cand.ok and cand.conflicts == ()
    assert w.content(cand.commit or "", B_FILE) == RED
    assert w.content(cand.commit or "", A_FILE) == RED
    # A worker edit of its own pinned test never rides along (taken from the pin).
    job.result = w.with_files(job.result, {A_FILE: b"def test_x():\n    pass\n"})
    again = _candidate(job, (A_GLOB,))
    assert w.content(again.commit or "", A_FILE) == RED


def test_own_globs_must_be_within_acceptance_globs(w: World) -> None:
    _b, job = _shared_build(w, glob=A_GLOB, files=SEARCH)
    with pytest.raises(ValueError):
        _candidate(job, ("tests/other/**",))


def test_narrow_pin_keeps_only_own_files(w: World) -> None:
    base = w.main()
    tree = w.with_files(w.tree(base), {A_FILE: RED, B_FILE: RED})
    t = w.test_card(globs=(A_GLOB, B_GLOB))
    pin = acceptance.pin(
        w.canonical, card_id=t.id, base_commit=base, test_result_tree=tree, acceptance_paths=(A_GLOB, B_GLOB)
    )
    own = acceptance.narrow(pin, (A_GLOB,))
    assert own.paths == (A_GLOB,) and set(own.file_hashes) == {A_FILE}
    assert own.commit == pin.commit and own.card_id == pin.card_id
    start = acceptance.build_start_tree(w.canonical, base_commit=base, pins=[own])
    assert A_FILE in w.files(start) and B_FILE not in w.files(start)


# ---------------------------------------------------------------------------
# R1: a PASS given on a candidate that already saw main's change is reused


def _pass_on(w: World, card: Card, attempt_id: str, cand: mergeq.Candidate) -> str:
    v = Verdict(
        card_id=card.id,
        attempt_id=attempt_id,
        head_sha=cand.commit or "",
        patch_id=cand.patch_id,
        diff_sha256=cand.diff_sha256,
        verifier_offering="agy.google_plan.default.none",
        served_model=None,
        diversity=Diversity.CROSS_VENDOR,
        rubric_version="r1",
        verdict=VerdictValue.PASS,
    )
    return store.insert_verdict(w.conn, v, now=T0 + 20)


def test_fresh_pass_on_candidate_is_reused_until_main_moves_again(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t, context_files=("docs/contract.json",))
    job = Build(w, b, SEARCH)
    w.advance_main({"docs/contract.json": b'{"v": 2}\n'})
    first = job.candidate()
    r1 = mergeq.reuse_decision(w.conn, card=b, candidate=first, effective_size=Size.SMALL)
    assert r1.code is mergeq.ReuseCode.FRESH_CONTEXT
    # The candidate SHA is judged (§9.1 item 3) and passes; the queue rebuilds from the same B.
    fresh = _pass_on(w, b, job.attempt_id, first)
    again = _candidate(job, job.globs, judged_head=first.commit)
    assert again.patch_id == first.patch_id and not again.touched_context
    assert again.judged_head == first.commit
    r2 = mergeq.reuse_decision(w.conn, card=b, candidate=again, effective_size=Size.SMALL)
    assert r2.code is mergeq.ReuseCode.REUSE and r2.verdict_id == fresh
    # main changes the context file once more after that PASS: judged again.
    w.advance_main({"docs/contract.json": b'{"v": 3}\n'})
    third = _candidate(job, job.globs, judged_head=first.commit)
    assert third.touched_context and third.context_hits == ("docs/contract.json",)
    r3 = mergeq.reuse_decision(w.conn, card=b, candidate=third, effective_size=Size.SMALL)
    assert r3.code is mergeq.ReuseCode.FRESH_CONTEXT


def test_fresh_pass_also_ends_the_sensitive_rejudge(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main({"src/auth/login.py": b"def login():\n    return False\n"})
    first = job.candidate()
    r1 = mergeq.reuse_decision(w.conn, card=b, candidate=first, effective_size=Size.LARGE)
    assert r1.code is mergeq.ReuseCode.FRESH_SENSITIVE
    _pass_on(w, b, job.attempt_id, first)
    again = _candidate(job, job.globs, judged_head=first.commit)
    r2 = mergeq.reuse_decision(w.conn, card=b, candidate=again, effective_size=Size.LARGE)
    assert r2.code is mergeq.ReuseCode.REUSE


def test_judged_head_not_on_main_falls_back_to_base(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t, context_files=("docs/contract.json",))
    job = Build(w, b, SEARCH)
    w.advance_main({"docs/contract.json": b'{"v": 2}\n'})
    # A wip-like head whose parent is B (an ordinary attempt verdict) or junk: measured from B.
    wip = w.canonical.commit_tree(job.result, [job.base], "orch: wip A1")
    for head in (wip, "0" * 40, "not-a-sha"):
        cand = _candidate(job, job.globs, judged_head=head)
        assert cand.touched_context and cand.judged_head is None


def test_reuse_refused_when_the_pass_is_not_the_judged_one(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t, context_files=("docs/contract.json",))
    job = Build(w, b, SEARCH)
    w.advance_main({"docs/contract.json": b'{"v": 2}\n'})
    first = job.candidate()
    # Measured from a judged main, but the PASS on this patch-id is the old one (head 000..).
    again = _candidate(job, job.globs, judged_head=first.commit)
    assert again.judged_head == first.commit
    r = mergeq.reuse_decision(w.conn, card=b, candidate=again, effective_size=Size.SMALL)
    assert r.needs_fresh_judge and r.code is mergeq.ReuseCode.FRESH_CHANGED


# ---------------------------------------------------------------------------
# R78: a FAIL is pinned to the patch-id across the lineage


def test_fail_on_patch_id_blocks_another_card_of_the_lineage(w: World) -> None:
    t = w.test_card()
    c1 = w.build_card(t)
    job1 = Build(w, c1, SEARCH, verdict=VerdictValue.FAIL)
    # The person re-plans: a new card for the same work joins the same lineage.
    cid = store.next_id(w.conn, ids.Kind.CARD)
    c2 = replace(c1, id=cid, spec=replace(c1.spec, slug=f"s-{cid}"), state=CardState.QUEUED)
    store.insert_cards(w.conn, [c2], now=T0)
    job2 = Build(w, c2, SEARCH)
    assert job2.patch_id == job1.patch_id
    assert store.find_pass_by_patch_id(w.conn, c2.id, job2.patch_id) is None
    cand = job2.candidate()
    reuse = mergeq.reuse_decision(w.conn, card=w.get(c2.id), candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.BLOCKED_FAIL and not reuse.may_merge
    assert reuse.prior_verdict_id == job1.verdict_id
    # Another lineage is not affected.
    other = w.build_card(t)
    job3 = Build(w, other, SEARCH)
    assert store.find_pass_by_patch_id(w.conn, other.id, job3.patch_id) is not None


# ---------------------------------------------------------------------------
# R28: unholding a card whose tests are pinned returns it to PINNED


def test_unhold_returns_a_pinned_card_to_pinned(w: World) -> None:
    e = w.test_card(globs=("tests/e2e/**",), end_to_end=True)
    store.set_acceptance(w.conn, e.id, acceptance.pin_ref(e.id), [("tests/e2e/test_flow.py", "h")], now=T0)
    plain = w.card(CardKind.CHORE, state=CardState.WAITING)
    for c in (e, plain):
        assert store.hold_card(w.conn, c.id, "보류", now=T0)
        assert store.unhold_card(w.conn, c.id, now=T0)
    assert w.get(e.id).state is CardState.PINNED and w.get(e.id).hold_reason is None
    assert w.get(plain.id).state is CardState.WAITING


# ---------------------------------------------------------------------------
# R29: a non-e2e test card no build card uses is refused at intake


def _intake(data: list[dict]) -> object:
    return intake(parse_cards(text(data)), goal=GOAL, existing_cards=[], issue_id=Issuer(), lineages=[])


def test_orphan_test_card_refused_at_intake() -> None:
    data = base_file()
    data[0]["acceptance"] = {"paths": ["tests/acceptance/search/**"], "test_ids": ["test_rank_order"]}
    orphan = [data[0], data[2]]  # the test card without the build card that uses it
    res = _intake(orphan)
    assert "bad_acceptance_card" in codes(res)  # type: ignore[arg-type]
    assert any(e.slug == "T1" for e in res.errors)  # type: ignore[attr-defined]
    ok = _intake(data)
    assert not ok.errors  # type: ignore[attr-defined]


# ---------------------------------------------------------------------------
# R72: snapshot refs of a merged card are dropped; reclaim keeps what the DB still names


def test_merge_drops_the_cards_wip_refs(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    other = w.build_card(t)
    job = Build(w, b, SEARCH)
    older = w.attempt(b, job.base, job.start)  # an earlier attempt of the same card
    keep = w.attempt(other, job.base, job.start)
    snap = w.canonical.commit_tree(job.result, [job.base], "orch: wip")
    for aid in (job.attempt_id, older, keep):
        assert w.canonical.update_ref_cas(f"refs/orch/wip/{aid}", snap, None)
    assert job.merge().kind is mergeq.OutcomeKind.MERGED
    refs = w.canonical.list_refs("refs/orch/wip")
    assert refs == {f"refs/orch/wip/{keep}": snap}


def test_reclaim_prunes_only_unreferenced_objects(w: World) -> None:
    c = w.canonical
    gone = w.blob(b"unreferenced snapshot bytes\n")
    db_only = b"only the DB names this tree\n"
    kept_blob = w.blob(db_only)
    kept_tree = w.with_files(w.tree(w.main()), {"db_only.txt": db_only})
    assert c.has_object(gone) and c.has_object(kept_tree)
    with c.lock():
        c.reclaim([kept_tree], expire="now")
    assert not c.has_object(gone)
    assert c.has_object(kept_tree) and c.has_object(kept_blob)
    assert c.has_object(w.main()) and c.has_object(w.tree(w.main()))
    with pytest.raises(ValueError):
        c.reclaim(["HEAD"])
    with pytest.raises(ValueError):
        c.reclaim([], expire="now --all")
