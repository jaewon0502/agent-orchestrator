"""Fix round 2, cluster "tests": four tests that failed under CPU load (S37, S46, S47, S48).

Each test here runs the repo's test body with the one change a loaded runner makes to it:
one card's worker is slower than the other's, the manager clock moves more passes before
the cards are ready, or every CLI start is slow. Each test failed before its fix.
"""

from __future__ import annotations

import time
from collections.abc import Iterator
from pathlib import Path

import pytest

import test_review_integ_manager as integ
import test_review_judge_manager as jm
from e2e import test_e2e_blocking as blocking
from e2e.harness import E2EWorld
from orch.manager import schedule
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path) -> Iterator[World]:
    w = World(tmp_path)
    yield w
    w.close()


@pytest.fixture
def e2e_world(tmp_path: Path) -> Iterator[E2EWorld]:
    w = E2EWorld(tmp_path)
    yield w
    w.close()


def slow_worker(monkeypatch: pytest.MonkeyPatch, slug: str, secs: float) -> None:
    """The worker thread of card ``slug`` starts its attempt ``secs`` later (a busy CPU)."""
    real = schedule.run_attempt

    def slowed(plan, **kw):
        if plan.card.spec.slug == slug:
            time.sleep(secs)
        return real(plan, **kw)

    monkeypatch.setattr(schedule, "run_attempt", slowed)


def test_s37_judge_dispatch_test_holds_when_ch2_is_ready_first(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Before: CH2 was judged and merged before CH1 reached JUDGING; `assert boom` failed.
    slow_worker(monkeypatch, "CH1", 2.0)
    integ.test_one_judge_dispatch_that_raises_does_not_block_the_others(world, monkeypatch)


def test_s46_r2_cancel_test_holds_when_the_e2e_cards_job_comes_first(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Before: the e2e card's R2 job was the one blocked; stopping CH1 cancelled nothing.
    slow_worker(monkeypatch, "CH1", 2.0)
    integ.test_card_stop_cancels_the_running_r2_job_and_counts_nothing(world, monkeypatch)


def test_s47_reset_pace_test_holds_when_the_cards_need_many_passes(world: World) -> None:
    # Before: 18 passes of 600 s used up the 3 h window before the five chores waited, every
    # card was judged and merged, and the first drive timed out.
    world.step = 600.0
    jm.test_waiting_judges_are_released_at_the_reset_pace_r48(world)


@pytest.mark.slow
def test_s48_hang_test_holds_when_every_cli_start_is_slow(
    e2e_world: E2EWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Before: the 2 s deadline applied to every attempt, so slow starts timed out the retry
    # too; the card was held or ran more than two attempts.
    for harness in ("claude", "agy"):
        exe = e2e_world.bin / harness
        text = exe.read_text(encoding="utf-8")
        assert "import os, sys\n" in text
        exe.write_text(
            text.replace("import os, sys\n", "import os, sys, time\ntime.sleep(2.5)\n", 1), encoding="utf-8"
        )
    blocking.test_hanging_worker_is_killed_with_its_group_and_retried(e2e_world, monkeypatch)
