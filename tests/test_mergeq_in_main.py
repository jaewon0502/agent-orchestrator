"""orch.mergeq: an EMPTY candidate closes without a commit only when main already holds its
very tree (DN-35, owner 2026-12-07), and an end-to-end conflict hold keeps its fingerprint
(DN-02). Real git and a real DB, as in tests/test_mergeq.py."""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path

import pytest

from orch import events, mergeq
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import Git
from orch.model import CardState, HoldFingerprint, HoldKind, MergeStatus
from orch.store import repo as store
from test_mergeq import ACC_FILE, SEARCH, T0, Build, World

ACC_BODY = b"def test_rank():\n    from src.search import rank\n    assert rank()\n"


@pytest.fixture
def w(tmp_path: Path):
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    world = World(tmp_path, Git(cfg))
    yield world
    world.conn.close()


def _merging(w: World, job: Build) -> None:
    store.set_card_state(w.conn, job.card.id, CardState.MERGING, now=T0)


def test_a_candidate_whose_tree_is_main_closes_as_merged(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    main = w.advance_main({**SEARCH, ACC_FILE: ACC_BODY})  # the change and its tests are there
    cand = job.candidate()
    assert cand.empty and cand.in_main
    _merging(w, job)
    out = mergeq.close_in_main(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand, now=T0)
    assert out.kind is mergeq.OutcomeKind.MERGED and out.main_sha == main
    assert w.main() == main  # nothing was committed
    assert w.get(b.id).state is CardState.MERGED
    assert w.merge_row(job.merge_id).status is MergeStatus.MERGED
    ev = [e for e in events.list_events(w.conn) if e.kind is events.Kind.MERGED][-1]
    assert ev.payload["already_in_main"] is True and ev.payload["commit"] == main


def test_an_acceptance_only_candidate_is_never_closed(w: World) -> None:
    """Only the card's pinned acceptance file would reach main: never landed alone."""
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main(SEARCH)
    cand = job.candidate()
    assert cand.empty and not cand.in_main
    _merging(w, job)
    with pytest.raises(ValueError):
        mergeq.close_in_main(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand, now=T0)
    assert w.get(b.id).state is CardState.MERGING


def test_main_moving_after_the_candidate_requeues_the_close(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main({**SEARCH, ACC_FILE: ACC_BODY})
    cand = job.candidate()
    moved = w.advance_main({"docs/later.md": b"later\n"})
    _merging(w, job)
    out = mergeq.close_in_main(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand, now=T0)
    assert out.kind is mergeq.OutcomeKind.REQUEUED and out.main_sha == moved
    assert w.get(b.id).state is CardState.QUEUED
    assert w.merge_row(job.merge_id).status is MergeStatus.QUEUED


def test_an_end_to_end_conflict_hold_keeps_its_fingerprint(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, {"README.md": b"hello\nfrom build\n", **SEARCH})
    w.advance_main({"README.md": b"hello\nfrom main\n"})
    _merging(w, job)
    cand = replace(job.candidate(), end_to_end=True)  # the e2e branch: held, not reworked
    assert not cand.ok
    fp = HoldFingerprint(
        spec_sha256=store.card_spec_sha256(b.spec), base_tree=w.tree(w.main()), policy_hash="p"
    )
    mergeq.record_conflict(w.conn, merge_id=job.merge_id, candidate=cand, now=T0, fingerprint=fp)
    hold = store.card_hold(w.conn, b.id)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM and hold.fingerprint == fp
