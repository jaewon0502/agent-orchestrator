"""Generate reports and their parsed claims for worker_status_parity.rs."""

from __future__ import annotations

import json
import sys
from dataclasses import asdict

sys.path.insert(0, sys.argv[1])

from orch.handoff import BLOCKED_REASONS, parse_worker_status  # noqa: E402


def reports():
    claims = {"done": "finished", "remaining": "", "caution": "", "ruled_out": []}
    done = {"status": "done", "claims": claims}
    blocked = {**done, "status": "blocked"}
    yield done
    yield blocked
    for reason in [*BLOCKED_REASONS, None, "", "other", 1, []]:
        yield {**blocked, "blocked_reason": reason}
        yield {**done, "blocked_reason": reason}
    for status in ["Done", " blocked", "fail", None, False, {}]:
        yield {**done, "status": status}
    yield {"claims": claims}
    yield {"status": "done"}
    yield {**done, "extra": "field"}
    for bad in [None, [], "", 1, True, {**claims, "extra": ""}]:
        yield {**done, "claims": bad}
    for key in claims:
        yield {**done, "claims": {k: v for k, v in claims.items() if k != key}}
        yield {**done, "claims": {**claims, key: None}}
    for bad in ["none", [False], ["entry"] * 20 + [1]]:
        yield {**done, "claims": {**claims, "ruled_out": bad}}
    yield from [False, None, 1, [], "", "{", json.dumps(done), "blocked"]
    yield {
        **done,
        "claims": {
            "done": "\r\n \x1b[31m<done>\x1b[0m\tline\rnext\x07 ",
            "remaining": "＜tag＞\u2028line\u2029next\u200b\u202e\ue000\x85\tﬁ",
            "caution": " \u00a0e\u0301\x1b]0;hidden\x07\t\x1bMend ",
            "ruled_out": ["\x1b]title\x1b\\ok", "a\r\nb\rc", "\x00", " \u3000 "],
        },
    }
    # Harmless example delimiters exercise masking after control removal.
    marker = "PRIVATE KEY"
    example = f"-----BE\u200bGIN {marker}-----\nexample only\n-----END {marker}-----"
    yield {**done, "claims": {**claims, "done": example}}
    for length in [1999, 2000, 2001]:
        yield {
            **done,
            "claims": {
                "done": "😀" * length,
                "remaining": "abc " * 500 + "more",
                "caution": "ﬁ" * 1001,
                "ruled_out": ["é" * n for n in range(498, 520)],
            },
        }


cases = []
for report in reports():
    for obj in (report, json.dumps(report)):
        parsed = parse_worker_status(obj)
        cases.append((obj, asdict(parsed) if parsed else None))
json.dump(cases, sys.stdout)
