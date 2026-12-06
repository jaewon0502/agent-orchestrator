"""Review round 2, merge cluster (DESIGN §3.1, §3.2 item 2, §5, §8.1 item 3, §8.5, §9.1).

S0/S25 build cards sharing a test card with nested acceptance paths, S24 a
persistent update-ref error (stale ref lock), S26 CAS error with main unchanged,
S27 FAIL on the end-to-end card's patch-id, S39 unpinned test-card dependency.
"""

from __future__ import annotations

import copy
from pathlib import Path
from typing import Any

import pytest

from orch import cards, mergeq
from orch.gitops import Canonical, GitError
from orch.model import (
    Acceptance,
    CardKind,
    CardSpec,
    CardState,
    DoneCriterion,
    MergeStatus,
    Size,
    VerdictValue,
)
from orch.store import repo as store
from test_cards import base_file, by_slug, codes, run, stored
from test_mergeq import E2E, E2E_FILE, SEARCH, T0, Build, World, _card, git, w  # noqa: F401
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

# ---------------------------------------------------------------------------
# S0/S25: build cards of one test card must split its acceptance paths


def _shared(b1_paths: list[str], b2_paths: list[str], *t_owns: str) -> list[dict[str, Any]]:
    """T1 owns ``t_owns``; B1 and B2 (after B1) both name it."""
    data = base_file()
    t1, b1, e = data
    t1["owns_paths"] = list(t_owns or ("tests/acceptance/**",))
    b1["acceptance"]["paths"] = b1_paths
    b2 = copy.deepcopy(b1)
    b2.update(slug="B2", owns_paths=["src/other/**"], depends_on=["B1"])
    b2["acceptance"]["paths"] = b2_paths
    b2["acceptance"]["test_ids"] = ["test_other"]
    return [t1, b1, b2, e]


@pytest.mark.parametrize(
    ("b1_paths", "b2_paths", "t_owns"),
    [
        (["tests/acceptance/**"], ["tests/acceptance/other/**"], "tests/acceptance/**"),  # nested
        (["tests/acceptance/other/**"], ["tests/acceptance/**"], "tests/acceptance/**"),  # other order
        (["tests/acceptance/search/**"], ["tests/acceptance/search/**"], "tests/acceptance/search/**"),
        (["tests/acceptance/search/**"], ["tests/acceptance/search/t.py"], "tests/acceptance/search/**"),
    ],
)
def test_overlapping_acceptance_paths_of_builds_sharing_a_test_card_refused(
    b1_paths: list[str], b2_paths: list[str], t_owns: str
) -> None:
    result = run(_shared(b1_paths, b2_paths, t_owns))
    assert codes(result) == {cards.E_ACCEPTANCE_OVERLAP}, result.errors
    err = result.errors[0]
    assert err.slug == "B2" and "B1" in err.message_ko


def test_disjoint_acceptance_paths_of_builds_sharing_a_test_card_accepted() -> None:
    paths = ("tests/acceptance/search/**", "tests/acceptance/other/**")
    result = run(_shared([paths[0]], [paths[1]], *paths))
    assert result.ok, result.errors


def _stored_pair(build_state: CardState) -> list[Any]:
    """A pinned test card C00009 and its build card C00010 (tests/acceptance/login/**)."""
    crit = (DoneCriterion(runner="pytest", argv=("pytest",)),)
    test = stored(
        CardSpec(
            slug="OT",
            kind=CardKind.TEST,
            title="t",
            instructions="i",
            owns_paths=("tests/acceptance/login/**",),
            done_criteria=crit,
        ),
        "C00009",
        state=CardState.PINNED,
    )
    build = stored(
        CardSpec(
            slug="OB",
            kind=CardKind.BUILD,
            title="b",
            instructions="i",
            owns_paths=("src/login/**",),
            acceptance=Acceptance(card="C00009", paths=("tests/acceptance/login/**",), test_ids=("t_login",)),
            done_criteria=crit,
        ),
        "C00010",
        state=build_state,
    )
    return [test, build]


def _new_build_on_stored_test(paths: list[str]) -> list[dict[str, Any]]:
    b2 = copy.deepcopy(base_file()[1])
    b2.update(slug="B2", owns_paths=["src/login2/**"])
    b2["acceptance"] = {"card": "C00009", "paths": paths, "test_ids": ["test_login2"]}
    return base_file() + [b2]


@pytest.mark.parametrize("state", [CardState.QUEUED, CardState.HELD, CardState.WAITING])
def test_overlap_with_a_stored_build_card_of_the_same_test_card_refused(state: CardState) -> None:
    data = _new_build_on_stored_test(["tests/acceptance/login/extra/**"])
    result = run(data, existing=_stored_pair(state))
    assert codes(result) == {cards.E_ACCEPTANCE_OVERLAP}, result.errors
    assert result.errors[0].slug == "B2" and "C00010" in result.errors[0].message_ko


@pytest.mark.parametrize("state", [CardState.CANCELLED, CardState.MERGED])
def test_cancelled_or_merged_stored_build_card_does_not_count(state: CardState) -> None:
    data = _new_build_on_stored_test(["tests/acceptance/login/extra/**"])
    result = run(data, existing=_stored_pair(state))
    assert result.ok, result.errors
    assert by_slug(result)["B2"].spec.acceptance.card == "C00009"  # type: ignore[union-attr]


# ---------------------------------------------------------------------------
# S24/S26: update-ref fails and main stays at main_old


def test_stale_main_lock_is_a_git_error_not_a_merge(w: World) -> None:  # noqa: F811
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    old = w.main()
    lock = w.canonical.path / "refs" / "heads" / "main.lock"
    lock.write_text("")
    try:
        out = job.merge(cand)
    finally:
        lock.unlink()
    assert out.kind is mergeq.OutcomeKind.GIT_ERROR and out.status is MergeStatus.QUEUED
    assert w.main() == old and out.main_sha == old
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.QUEUED and "git" in (row.reason or "")
    assert "main.lock" in (out.reason_ko or "")  # git's own line tells the person what is stuck
    assert w.get(b.id).state is CardState.QUEUED
    # The lock is gone: the same candidate merges.
    out2 = job.merge(cand)
    assert out2.kind is mergeq.OutcomeKind.MERGED and w.main() == cand.commit


def test_cas_error_with_main_unchanged_is_never_merged(w: World, monkeypatch: pytest.MonkeyPatch) -> None:  # noqa: F811
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    old = w.main()

    def broken(self: Canonical, ref: str, new: str, expected_old: str | None) -> bool:
        raise GitError(["git", "update-ref"], 128, b"fatal: cannot lock ref", "update-ref failed")

    monkeypatch.setattr(Canonical, "update_ref_cas", broken)
    out = job.merge(cand)
    assert out.kind is mergeq.OutcomeKind.GIT_ERROR
    assert w.main() == old
    assert w.merge_row(job.merge_id).status is MergeStatus.QUEUED
    assert w.get(b.id).state is CardState.QUEUED
    assert "cannot lock ref" in (out.reason_ko or "")


def test_persistent_git_error_stops_the_repo_queue(tmp_path: Path) -> None:
    """A persistent git fault stops the repo's merge queue with a HIGH event (T12: not a
    hold of the card, whose unhold would rerun paid work); it does not loop on rechecks."""
    from orch.manager.merging import INTEGRITY_RECHECK_S
    from test_manager_fakes import World as MWorld

    world = MWorld(tmp_path / "m")
    try:
        r2_jobs: list[object] = []
        real = world.r2.run
        world.r2.run = lambda job: (r2_jobs.append(job), real(job))[1]  # type: ignore[method-assign]
        m = world.start()
        _gid, (cid, _eid) = world.ready(m, "CH1")
        world.drive(m, lambda: world.state(m, cid) in (CardState.QUEUED, CardState.MERGING), timeout=120)
        lock = m.canonical("R1").path / "refs" / "heads" / "main.lock"
        lock.write_text("")
        before = len(r2_jobs)

        def stops() -> list[dict]:
            return [e for e in world.events(m, "integrity") if e["payload"].get("ok") is False]

        world.drive(m, lambda: bool(stops()), timeout=180)
        t0 = m.now()
        world.drive(m, lambda: m.now() - t0 > 10 * INTEGRITY_RECHECK_S, timeout=120)
        assert world.state(m, cid) is CardState.QUEUED
        assert stops()[-1]["level"] == "high" and "git" in stops()[-1]["payload"]["problems"][0]
        # Bounded: the one candidate recheck before the stop; the probe runs no R2 job.
        runs = {str(j.job_id).rsplit("-", 1)[0] for j in r2_jobs[before:] if str(j.job_id).startswith("M")}
        assert len(runs) <= 1, runs
        rows = m.conn.execute("SELECT status FROM merges WHERE card_id = ?", (cid,)).fetchall()
        assert rows and all(r["status"] == MergeStatus.QUEUED.value for r in rows)
        assert world.main_files(m).get("notes/CH1/a.txt") is None  # never merged
        lock.unlink()
        world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120)
    finally:
        world.close()


# ---------------------------------------------------------------------------
# S27: a FAIL on the end-to-end tests' patch-id blocks the e2e merge (§8.5)


def test_fail_on_e2e_patch_id_blocks_e2e_merge(w: World) -> None:  # noqa: F811
    e2e = w.test_card(globs=E2E, end_to_end=True)
    base = w.main()
    result = w.with_files(w.tree(base), {E2E_FILE: b"def test_flow():\n    assert True\n"})
    # A test card's verdict patch-id covers its own tests (no acceptance globs excluded).
    pid, _ = mergeq.verdict_patch_id(w.canonical, start_tree=w.tree(base), result_tree=result)
    a1 = w.attempt(e2e, base, w.tree(base))
    fail = w.verdict(e2e, a1, pid, VerdictValue.FAIL)
    a2 = w.attempt(e2e, base, w.tree(base))
    w.verdict(e2e, a2, pid, VerdictValue.PASS)  # a later PASS on the same content cannot overturn it
    pin = w.canonical.commit_for_tree(result, base)
    ref = f"refs/orch/acceptance/{e2e.id}"
    assert w.canonical.update_ref_cas(ref, pin, None)
    store.set_acceptance(w.conn, e2e.id, ref, w.canonical.file_hashes(result, E2E).items(), now=T0)
    cand = mergeq.build_e2e_candidate(w.canonical, card=w.get(e2e.id), base_commit=base, now=T0)
    assert cand.ok and cand.patch_id == pid
    r = mergeq.reuse_decision(w.conn, card=w.get(e2e.id), candidate=cand, effective_size=Size.SMALL)
    assert r.code is mergeq.ReuseCode.BLOCKED_FAIL and not r.may_merge and r.prior_verdict_id == fail


# ---------------------------------------------------------------------------
# S39: a non-e2e test-card dependency counts only once pinned


@pytest.mark.parametrize(
    "state",
    [CardState.WAITING, CardState.READY, CardState.RUNNING, CardState.HELD, CardState.CANCELLED],
)
def test_unpinned_test_dependency_blocks_the_merge(state: CardState) -> None:
    deps = {c.id: c for c in (_card("C00006", CardKind.TEST, state=state), _card("C00007", deps=("C00006",)))}
    assert mergeq.merge_blockers(deps["C00007"], deps) == ("C00006",)
    pinned = {**deps, "C00006": _card("C00006", CardKind.TEST, state=CardState.PINNED)}
    assert mergeq.merge_blockers(pinned["C00007"], pinned) == ()
