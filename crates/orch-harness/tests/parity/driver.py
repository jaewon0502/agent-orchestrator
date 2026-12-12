"""Python side of the orch-harness parity test (crates/orch-harness/tests/python_parity.rs).

Runs the frozen reference helpers of ``src/orch/adapters/base.py`` on the cases the Rust
test sends and prints what came out. No network, no CLI.

Usage: python3 -I driver.py <repository>/src < cases
Input, one JSON object per line: ``{"op": ..., ...}``. Output, one JSON value per line.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path
from types import SimpleNamespace

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

try:
    from orch.adapters import base
except ImportError as e:  # the Rust test prints this and fails
    sys.exit(f"cannot import the orch reference from {sys.argv[1]}: {e}")


def run(case: dict) -> object:
    op = case["op"]
    if op == "lists":
        return {"secret": list(base.SECRET_HOME_PATHS), "toolchain": list(base.TOOLCHAIN_HOME_PATHS)}
    if op == "parse_version":
        v = base.parse_version(case["text"])
        return None if v is None else list(v)
    if op == "version_in_range":
        v = case["version"]
        try:
            return base.version_in_range(None if v is None else tuple(v), case["spec"])
        except ValueError:
            return "error"
    if op == "version_allowed":
        v = case["version"]
        try:
            return base.version_allowed(None if v is None else tuple(v), case["spec"], case["allowed"])
        except ValueError:
            return "error"
    if op == "upgrade_required":
        return base.UPGRADE_REQUIRED_RE.search(case["text"]) is not None
    if op == "flags":
        return sorted(base.flags_from_help(case["text"], loose=case["loose"]))
    if op == "commands":
        return sorted(base.commands_from_help(case["text"]))
    if op == "rule_path":
        cap = SimpleNamespace(
            workspace_rule_names=tuple(case["names"]), workspace_rule_root_names=tuple(case["roots"])
        )
        return base.is_workspace_rule_path(cap, case["path"])
    if op == "secret_paths":
        out = base.home_secret_paths(
            Path(case["home"]), skip=case["skip"], extra=[Path(e) for e in case["extra"]]
        )
        return [str(p) for p in out]
    if op == "toolchain_paths":
        out = base.home_toolchain_paths(
            Path(case["home"]), case["path_env"], denied=[Path(d) for d in case["denied"]]
        )
        return [str(p) for p in out]
    raise SystemExit(f"unknown op {op!r}")


for line in sys.stdin:
    if line.strip():
        print(json.dumps(run(json.loads(line))), flush=True)
