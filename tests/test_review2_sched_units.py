"""Review round 2, sched cluster: unit tests (S10 pin per build card, S12 spawn OSError)."""

from __future__ import annotations

import dataclasses
import errno
from pathlib import Path

import pytest

from orch import proc
from orch.acceptance import Pin
from orch.manager.schedule import build_card_pin
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState
from orch.types import Outcome
from test_attempt import Env, init_line, result_line
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def env(tmp_path: Path) -> Env:
    return Env(tmp_path)


# --------------------------------------------------------------------------- S12


@pytest.mark.parametrize(
    "target, err, code",
    [
        ("spawn", BlockingIOError(errno.EAGAIN, "Resource temporarily unavailable"), "spawn_failed"),
        ("spawn", OSError(errno.EMFILE, "Too many open files"), "spawn_failed"),
        ("write_launch_files", OSError(errno.ENOSPC, "No space left on device"), "launch_files_failed"),
    ],
)
def test_an_oserror_starting_the_worker_is_transient_not_harness_drift(env, monkeypatch, target, err, code):
    """S12: a failed fork or a full disk is a passing condition (§5 transient), never
    harness_drift (which turns every offering of the harness off)."""
    env.fake([init_line(env.worktree), result_line()])

    def boom(*a, **kw):
        raise err

    monkeypatch.setattr(proc, target, boom)
    res = env.run()
    assert not res.spawned and res.result_tree is None
    assert res.outcome is Outcome.TRANSIENT and not res.counts_as_failure
    assert res.classification is not None and res.classification.outcome is Outcome.TRANSIENT
    assert code in res.reason


def test_unsafe_launch_files_stay_harness_drift(env, monkeypatch):
    """S12: only the OSError codes became transient; an unsafe launch path is still drift."""
    env.fake([init_line(env.worktree), result_line()])

    def unsafe(*a, **kw):
        raise proc.UnsafePathError("symlink")

    monkeypatch.setattr(proc, "write_launch_files", unsafe)
    res = env.run()
    assert not res.spawned and res.outcome is Outcome.HARNESS_DRIFT


# --------------------------------------------------------------------------- S10


def _card(cid: str, kind: CardKind, acc: Acceptance | None, owns: tuple[str, ...] = ()) -> Card:
    spec = CardSpec(slug=cid, kind=kind, title=cid, instructions="x", owns_paths=owns, acceptance=acc)
    return Card(id=cid, goal_id="G1", repo_id="R1", lineage_id="L" + cid, spec=spec, state=CardState.WAITING)


def _pin(paths: tuple[str, ...], files: tuple[str, ...]) -> Pin:
    return Pin(
        card_id="T1",
        ref="refs/orch/acceptance/T1",
        commit="0" * 40,
        tree="1" * 40,
        paths=paths,
        file_hashes={f: "h" for f in files},
    )


def test_build_card_pin_keeps_the_test_cards_own_files_and_drops_other_builds_tests():
    """S10: the test card's own acceptance.paths (shared case data) go with every build
    card; another build card's tests never do (R0)."""
    t1 = _card("T1", CardKind.TEST, Acceptance(card="", paths=("t/helpers/**",), test_ids=()))
    b1 = _card("B1", CardKind.BUILD, Acceptance(card="T1", paths=("t/a/**",), test_ids=("test_a",)))
    b2 = _card("B2", CardKind.BUILD, Acceptance(card="T1", paths=("t/b/**",), test_ids=("test_b",)))
    files = ("t/a/test_a.py", "t/b/test_b.py", "t/helpers/cases.json")
    full = _pin(("t/helpers/**", "t/a/**", "t/b/**"), files)
    cards = [t1, b1, b2]
    p1 = build_card_pin(full, b1, t1, cards)
    assert set(p1.file_hashes) == {"t/a/test_a.py", "t/helpers/cases.json"}
    assert set(p1.paths) == {"t/a/**", "t/helpers/**"} and set(p1.paths) <= set(full.paths)
    p2 = build_card_pin(full, b2, t1, cards)
    assert set(p2.file_hashes) == {"t/b/test_b.py", "t/helpers/cases.json"}


def test_build_card_pin_does_not_carry_a_test_glob_that_overlaps_another_build():
    """S10: a broad test-card glob would carry B2's red tests with B1: not carried."""
    t1 = _card("T1", CardKind.TEST, Acceptance(card="", paths=("t/**",), test_ids=()))
    b1 = _card("B1", CardKind.BUILD, Acceptance(card="T1", paths=("t/a/**",), test_ids=("test_a",)))
    b2 = _card("B2", CardKind.BUILD, Acceptance(card="T1", paths=("t/b/**",), test_ids=("test_b",)))
    full = _pin(("t/**", "t/a/**", "t/b/**"), ("t/a/test_a.py", "t/b/test_b.py"))
    p1 = build_card_pin(full, b1, t1, [t1, b1, b2])
    assert set(p1.file_hashes) == {"t/a/test_a.py"} and p1.paths == ("t/a/**",)
    # A cancelled sibling's red tests stay pinned: still not carried.
    gone = dataclasses.replace(b2, state=CardState.CANCELLED)
    assert set(build_card_pin(full, b1, t1, [t1, b1, gone]).file_hashes) == {"t/a/test_a.py"}
    # Alone on its test card, a test file under the test card's own glob that no build card owns
    # is not carried (T4).
    p_alone = build_card_pin(full, b1, t1, [t1, b1])
    assert set(p_alone.file_hashes) == {"t/a/test_a.py"}
