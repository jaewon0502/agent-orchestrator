"""Opt-in: the five-card goal with R2 in a real container (DESIGN §7.1 R2, §14 P1a, §17.1).

Skipped unless ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE name an image that already holds
python and pytest (nothing is built or pulled: the runners use ``--pull=never``).

- ORCH_R2_SSH_TARGET set: a ``docker_remote`` host, RemoteDockerBackend over ssh (the
  P1a default R2 place). Its ControlMaster socket lives in a fresh 0700 dir under /tmp.
- otherwise: the ``docker_local`` host, DockerLocalBackend on this machine.

The hosts are built by the production ``r2_factory`` choice (kind + ssh_target), only
the control dir differs. Every job must come back without an infra or cleanup error.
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
from orch.control.schema import HostConfig
from orch.runners.base import R2Job, R2Result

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


class Recording:
    """Wraps the real backend: keeps each job id and result."""

    def __init__(self, inner: Any) -> None:
        self.inner = inner
        self.results: list[tuple[str, R2Result]] = []

    def run(self, job: R2Job) -> R2Result:
        res = self.inner.run(job)
        self.results.append((job.job_id, res))
        return res

    def describe(self) -> dict[str, object]:
        return self.inner.describe()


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

    try:
        five_card_flow(
            world,
            monkeypatch,
            host_id=host_id,
            job_ids=lambda: [jid for r in made for jid, _ in r.results],
            timeout=900.0,
            r2_factory=factory,
            r2_timeout_s=300.0,
        )
        (rec,) = made
        for jid, res in rec.results:
            assert res.infra_error is None and res.cleanup_error is None, (jid, res)
    finally:
        if TARGET:
            subprocess.run(
                ["ssh", "-o", f"ControlPath={control}/ssh-%C", "-O", "exit", TARGET],
                capture_output=True,
                timeout=30,
            )
        shutil.rmtree(control, ignore_errors=True)
