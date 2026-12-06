"""Review round 3, rules cluster (T1/T15): re-measure the shadow lists in a real R2 image.

``orch.protected`` lists the standard library modules the R2 runner imports, measured in
orch-r2:p1a. A new image (Python, pytest or plugins) must be measured again: this opt-in
test puts a ``<name>.py`` that writes a marker at the tree root and under ``src/`` for every
standard library name of the image's Python, runs the R2 pytest form in the image with a
pytest.ini, a pyproject.toml and a pytest.toml config (a TOML config makes pytest import
tomllib), and requires every module the runner imported to be on the list for that place.
Opt in: ORCH_DOCKER_TESTS=1 ORCH_R2_IMAGE=<image> (docker on the test machine).
"""

from __future__ import annotations

import os
import subprocess

import pytest

from orch import protected as prot

#: The measurement itself lives in the manager now (DN-32): it runs once per image id as
#: a free R2 job and nonexec adds what it finds to the built-in lists.
PROBE = prot.SHADOW_PROBE_SCRIPT


@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1" or not os.environ.get("ORCH_R2_IMAGE"),
    reason="set ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE (the R2 image to measure)",
)
def test_every_stdlib_module_the_image_runner_imports_is_listed(tmp_path):
    image = os.environ["ORCH_R2_IMAGE"]
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode != 0:
        pytest.skip(f"image {image} is not on this machine")
    out = subprocess.run(
        [
            "docker",
            "run",
            "--rm",
            "--network=none",
            image,
            "sh",
            "-c",
            PROBE + 'cat "$1"\n',
            "sh",
            "/tmp/probe.out",
        ],
        capture_output=True,
        text=True,
        timeout=5400,
    )
    measured = set(prot.parse_shadow_probe(out.stdout))  # raises when the probe did not finish
    assert measured - set(prot.BUILTIN_SHADOW_NAMES) == set(), out.stderr[-2000:]
    assert "tomllib" in measured
