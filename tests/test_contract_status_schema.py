"""The `orch status --json` schema of the Rust contract (crates/orch-contract/status_schema.json,
DESIGN.md §27.4) states the id rule its decoder checks: `TargetRef.id` is the one spelling of a
manager id that `ids::format_id` gives, so `G01` and `C000007` fail the schema as they fail the
decoder. The workspace has no regex engine, so the pattern is run here; JSON Schema patterns are
ECMA-262, which agrees with Python's `re` on what this one uses (anchors, classes, counted
repetition, alternation). `fullmatch` keeps `$` from matching before a final newline.
"""

import json
import re
from pathlib import Path

SCHEMA = Path(__file__).resolve().parent.parent / "crates/orch-contract/status_schema.json"


def _id_pattern() -> str:
    schema = json.loads(SCHEMA.read_text(encoding="utf-8"))
    return schema["$defs"]["TargetRef"]["properties"]["id"]["pattern"]


def test_target_ref_ids_have_one_spelling_in_the_status_schema():
    pattern = _id_pattern()
    assert pattern.startswith("^") and pattern.endswith("$"), pattern
    good = ["G1", "R7", "L11", "A33", "N3", "C00001", "C00042", "C99999", "C123456"]
    good += ["M18446744073709551615"]
    good += [letter + "42" for letter in "RGLAVMEDFBKN"]
    bad = ["G01", "G0001", "R007", "A00033", "L00011", "C000007", "C0000042", "C0042"]
    bad += ["C00000", "G0", "G", "C", "X12", "g1", "G1a", "G-1", "G١", "G1\n", " G1"]
    bad += ["G" + "0" * 10_000 + "1", "G1" + "0" * 20, "C42"]
    assert [i for i in good if not re.fullmatch(pattern, i)] == []
    assert [i[:12] for i in bad if re.fullmatch(pattern, i)] == []
    # Known difference: the pattern bounds the digits (20, as many as u64::MAX has), not the
    # value, so a 20-digit number above u64::MAX passes the schema and fails the decoder.
    assert re.fullmatch(pattern, "E" + "9" * 20)
