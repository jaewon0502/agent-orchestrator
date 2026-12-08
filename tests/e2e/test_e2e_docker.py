"""Opt-in: the five-card goal with R2 in a real container (DESIGN §7.1 R2, §14 P1a, §17.1).

Skipped unless ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE name an image that already holds
python and pytest (nothing is built or pulled: the runners use ``--pull=never``).

- ORCH_R2_SSH_TARGET set: a ``docker_remote`` host, RemoteDockerBackend over ssh (the
  P1a default R2 place). Its ControlMaster socket lives in a fresh 0700 dir under /tmp.
- otherwise: the ``docker_local`` host, DockerLocalBackend on this machine.

The hosts are built by the production ``r2_factory`` choice (kind + ssh_target), only
the control dir differs. The test's wrapper keeps the backend's own ``preflight`` and
``cancel``, so the manager gates the place as in production: the DN-19 readiness check
and the DN-32 import-shadow measurement (one free R2 job per image id, about 4 minutes on
a Mac) run before the first paid attempt, and main's DN-13 baseline runs in R2 once the
place is ready (it holds paid attempts back only when main cannot be collected or run;
nothing makes an attempt wait for it). Every job must come back without an infra or
cleanup error.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any

import pytest

from e2e.harness import E2EWorld
from e2e.test_e2e_flow import five_card_flow
from orch import protected
from orch.control.schema import HostConfig
from orch.runners.base import R2Job, R2Result
from orch.runners.docker import Preflight
from orch.store import repo as store

IMAGE = os.environ.get("ORCH_R2_IMAGE", "")
TARGET = os.environ.get("ORCH_R2_SSH_TARGET", "")

pytestmark = [
    pytest.mark.docker,
    pytest.mark.slow,
    pytest.mark.skipif(
        os.environ.get("ORCH_DOCKER_TESTS") != "1" or not IMAGE,
        reason="set ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE (and ORCH_R2_SSH_TARGET for a remote VM)",
    ),
]

REMOTE_HOST = """
[hosts.vm1]
kind = "docker_remote"
enabled = true
ssh_target = "{target}"
r2_image = "{image}"
"""

#: The manager's own free R2 jobs (r2places): the DN-32 measurement and main's DN-13
#: baseline. They belong to no attempt or merge. The readiness check's job runs inside
#: the backend's preflight and is not seen by the wrapper.
SHADOW_JOB = "shadow-"
BASELINE_JOB = "base-"
FREE_JOBS = (SHADOW_JOB, BASELINE_JOB)
#: The five-card flow's repository (e2e.harness).
REPO_ID = "R1"
#: Real seconds for the whole goal: the measurement alone took 228-234 s on a Mac.
GOAL_TIMEOUT_S = 1800.0


class Recording:
    """Wraps the real backend: keeps each job id and result and each readiness check.
    Every other attribute (``cancel``, ``describe``, ...) is the real backend's, so the
    manager sees what production sees (a backend without ``preflight`` would count as a
    test fake and skip DN-19, DN-32 and the R2 baseline)."""

    def __init__(self, inner: Any) -> None:
        self.inner = inner
        self.results: list[tuple[str, R2Result]] = []
        self.preflights: list[Preflight] = []

    def run(self, job: R2Job) -> R2Result:
        res = self.inner.run(job)
        self.results.append((job.job_id, res))
        return res

    def preflight(self, image: str, **kw: Any) -> Preflight:
        res = self.inner.preflight(image, **kw)
        self.preflights.append(res)
        return res

    def __getattr__(self, name: str) -> Any:
        # Only names the wrapper lacks get here; "inner" itself must not recurse while
        # the object is half built (copy, pickle).
        if name == "inner":
            raise AttributeError(name)
        return getattr(self.inner, name)


def configure_hosts(world: E2EWorld) -> str:
    """Point the applied hosts.toml at the real R2 place; returns that host's id."""
    path = world.paths.control_file("hosts.toml")
    text = path.read_text(encoding="utf-8")
    assert 'r2_image = "orch-r2:local"' in text
    if TARGET:
        text = text.replace('kind = "docker_local"\nenabled = true', 'kind = "docker_local"\nenabled = false')
        path.write_text(text + REMOTE_HOST.format(target=TARGET, image=IMAGE), encoding="utf-8")
        return "vm1"
    path.write_text(text.replace('r2_image = "orch-r2:local"', f'r2_image = "{IMAGE}"'), encoding="utf-8")
    return "docker_local"


def assert_place_was_checked(world: E2EWorld, m: Any, rec: Recording, host_id: str) -> None:
    """DN-19, DN-32 and DN-13 on the real place: the readiness check passed on one image id,
    the shadow names were measured once in R2 and stored, the checks used that stored
    result (the place's R2 plan carries it) instead of measuring again, and main's
    baseline ran in R2 and passed."""
    assert rec.preflights and all(p.ok for p in rec.preflights), rec.preflights
    (image_id,) = {p.image_id for p in rec.preflights}
    assert image_id and rec.preflights[0].tools.get("python3") and rec.preflights[0].tools.get("pytest")
    ready = world.events(m, "r2_preflight")
    assert ready and all(e["payload"]["ok"] is True for e in ready), ready
    assert {e["subjects"]["host"] for e in ready} == {host_id}

    shadow = [jid for jid, _ in rec.results if jid.startswith(SHADOW_JOB)]
    assert len(shadow) == 1, [jid for jid, _ in rec.results]
    (probe,) = world.events(m, "r2_image_probe")
    assert probe["subjects"] == {"host": host_id} and probe["payload"]["image"] == image_id[:19], probe
    img = store.get_r2_image(m.conn, image_id)
    assert img is not None and img.shadow_probed_at is not None and img.shadow_names
    assert set(protected.BUILTIN_SHADOW_NAMES) <= set(img.shadow_names)
    assert probe["payload"]["names"] == len(img.shadow_names)
    plan = m.r2_plan()
    assert plan is not None and plan.host_id == host_id and plan.image_id == image_id
    assert plan.shadow_names == img.shadow_names

    # DN-13: main's full tests ran in the container (``base-`` jobs) and passed. Only
    # finished runs have an event: the last job may still be on its way back.
    assert any(jid.startswith(BASELINE_JOB) for jid, _ in rec.results), [jid for jid, _ in rec.results]
    baselines = world.events(m, "baseline")
    assert baselines, "no baseline event"
    for e in baselines:
        assert e["subjects"] == {"repo": REPO_ID} and e["payload"]["outcome"] == "pass", e

    # §11.2: a stop's cancel reaches the real backend (no such job: nothing to kill).
    assert rec.cancel("no-such-job") is False


def test_five_cards_merge_with_r2_in_a_real_container(world: E2EWorld, monkeypatch) -> None:
    host_id = configure_hosts(world)
    control = Path(tempfile.mkdtemp(prefix="orch-e2e-", dir="/tmp"))
    control.chmod(0o700)
    made: list[Recording] = []

    def factory(host: HostConfig) -> Recording:
        world.r2_hosts.append(host.id)
        if host.kind == "docker_remote" and host.ssh_target:
            from orch.runners.remote import RemoteDockerBackend

            backend: Any = RemoteDockerBackend(host.ssh_target, control_dir=control)
        else:
            from orch.runners.docker import DockerLocalBackend

            backend = DockerLocalBackend()
        made.append(Recording(backend))
        return made[-1]

    def card_jobs() -> list[str]:
        return [jid for r in made for jid, _ in r.results if not jid.startswith(FREE_JOBS)]

    try:
        five_card_flow(
            world,
            monkeypatch,
            host_id=host_id,
            job_ids=card_jobs,
            timeout=GOAL_TIMEOUT_S,
            r2_factory=factory,
            r2_timeout_s=300.0,
        )
        (rec,) = made
        for jid, res in rec.results:
            assert res.infra_error is None and res.cleanup_error is None, (jid, res)
        assert_place_was_checked(world, world.managers[-1], rec, host_id)
    finally:
        if TARGET:
            subprocess.run(
                ["ssh", "-o", f"ControlPath={control}/ssh-%C", "-O", "exit", TARGET],
                capture_output=True,
                timeout=30,
            )
        shutil.rmtree(control, ignore_errors=True)
