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

PROBE = r"""#!/bin/bash
set -u
export PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 PYTHONDONTWRITEBYTECODE=1
names=$(python3 -c 'import sys; b = set(sys.builtin_module_names)
print(" ".join(sorted(n for n in sys.stdlib_module_names if n.isidentifier() and n not in b)))')
for cfg in ini pyproject pytesttoml; do
for layout in root src; do
  for n in $names; do
    r=/tmp/w/$cfg-$layout-$n
    mkdir -p "$r/tests"
    if [ $layout = root ]; then mod=$r/$n.py; pp=.; else mkdir -p "$r/src"; mod=$r/src/$n.py; pp=src; fi
    case $cfg in
      ini) printf '[pytest]\npythonpath = %s\n' $pp > "$r/pytest.ini" ;;
      pyproject) printf '[project]\nname = "x"\n\n[tool.pytest.ini_options]\npythonpath = ["%s"]\n' $pp \
        > "$r/pyproject.toml" ;;
      pytesttoml) printf '[pytest]\npythonpath = ["%s"]\n' $pp > "$r/pytest.toml" ;;
    esac
    printf 'import os\nopen(os.environ["MARK"], "a").write("x")\n' > "$mod"
    printf 'def test_ok():\n    assert 1\n\n\ndef test_fail():\n    assert {"a": 1} == {"a": 2}\n' \
      > "$r/tests/test_x.py"
    (cd "$r" && MARK="$r.mark" timeout 60 pytest -q -o junit_family=xunit1 -p no:cacheprovider \
      --junitxml="$r.xml" >/dev/null 2>&1 </dev/null)
    [ -f "$r.mark" ] && echo "IMPORTED $cfg $layout $n"
  done
done
done
echo DONE
"""


@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1" or not os.environ.get("ORCH_R2_IMAGE"),
    reason="set ORCH_DOCKER_TESTS=1 and ORCH_R2_IMAGE (the R2 image to measure)",
)
def test_every_stdlib_module_the_image_runner_imports_is_listed(tmp_path):
    image = os.environ["ORCH_R2_IMAGE"]
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode != 0:
        pytest.skip(f"image {image} is not on this machine")
    script = tmp_path / "probe.sh"
    script.write_text(PROBE, encoding="utf-8")
    script.chmod(0o755)
    out = subprocess.run(
        ["docker", "run", "--rm", "--network=none", "-v", f"{tmp_path}:/s:ro", image, "bash", "/s/probe.sh"],
        capture_output=True,
        text=True,
        timeout=5400,
    )
    assert "DONE" in out.stdout, out.stderr[-2000:]
    imported: dict[tuple[str, str], set[str]] = {}
    for line in out.stdout.splitlines():
        if line.startswith("IMPORTED "):
            _, cfg, layout, name = line.split()
            imported.setdefault((cfg, layout), set()).add(name)
    for cfg in ("ini", "pyproject", "pytesttoml"):
        assert imported.get((cfg, "root")), f"the probe saw no import at all ({cfg})"
        assert imported[cfg, "root"] - prot._ROOT_SHADOWS == set(), cfg
        assert imported.get((cfg, "src"), set()) - prot._SRC_SHADOWS == set(), cfg
    assert "tomllib" in imported["pyproject", "root"]
