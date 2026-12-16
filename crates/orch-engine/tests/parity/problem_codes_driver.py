"""Python side of the problem-code parity test (crates/orch-engine/tests/problem_codes_parity.rs).

Prints, as JSON, every string constant of the frozen reference ``orch.problem_codes`` in
declaration order (``all``) and, for each group, its codes in that same order (``groups``).

Usage: python3 -I problem_codes_driver.py <repository>/src
"""

from __future__ import annotations

import json
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import problem_codes  # noqa: E402

names = [k for k, v in vars(problem_codes).items() if k.isupper() and isinstance(v, str)]
codes = [getattr(problem_codes, k) for k in names]
groups = {
    k: [c for c in codes if c in v]
    for k, v in vars(problem_codes).items()
    if k.isupper() and isinstance(v, frozenset)
}
json.dump({"all": codes, "groups": groups}, sys.stdout)
