"""Fixtures of the e2e suite (DESIGN §14 P1a). Every test checks that no worker group is left."""

from __future__ import annotations

from collections.abc import Iterator
from pathlib import Path

import pytest

from e2e.harness import E2EWorld, short_root
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path) -> Iterator[E2EWorld]:
    w = E2EWorld(tmp_path)
    yield w
    w.close()


@pytest.fixture
def short_world() -> Iterator[E2EWorld]:
    """A world under a short /tmp root, for tests that serve the human socket."""
    with short_root() as root:
        w = E2EWorld(root)
        try:
            yield w
        finally:
            w.close()
