"""Python side of the events parity test (crates/orch-engine/tests/events_parity.rs).

Reads a JSON list of cases ``[kind, level, subjects, payload, now]`` on stdin, runs the
frozen reference ``events.emit`` for each on a new database, and prints, as JSON, each
case's result (the event id, or "error" for a ValueError), every stored events row, and the
reference's kinds, levels and subject keys.

A payload in which two keys of one object are stored as the same key (masked by
``redact.redact``, then cleaned and cut by ``events._clean``) is not emitted: the reference
would keep whichever value comes later in the payload's order, and the Rust port refuses it
(crates/orch-engine/src/events.rs, module notes). Its result is "error" when ``emit`` would
refuse the case before reading the payload, as the Rust port does, and otherwise
``{"collision": body}``, with the body the reference would have stored.

Usage: python3 -I events_driver.py <repository>/src <new database path>
"""

from __future__ import annotations

import json
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 3:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import events  # noqa: E402
from orch.redact import redact, redact_obj  # noqa: E402
from orch.store import db  # noqa: E402


def collides(obj: object) -> bool:
    if isinstance(obj, dict):
        keys = [events._clean(redact(k)) for k in obj]
        return len(set(keys)) < len(keys) or any(collides(v) for v in obj.values())
    if isinstance(obj, list):
        return any(collides(v) for v in obj)
    return False


conn = db.open_db(sys.argv[2])
db.migrate(conn)
results: list[object] = []
for kind, level, subjects, payload, now in json.load(sys.stdin):
    if collides(payload):
        try:
            # emit's checks before the payload, in its order.
            events.Kind(kind)
            events.Level(level)
            events._check_subjects(subjects or {})
        except ValueError:
            results.append("error")
        else:
            results.append({"collision": events._clean(redact_obj(dict(payload)))})
        continue
    try:
        results.append(events.emit(conn, kind, level, subject_ids=subjects, payload=payload, now=now))
    except ValueError:
        results.append("error")
rows = [
    list(r)
    for r in conn.execute("SELECT n, id, ts, kind, level, subject_ids, payload FROM events ORDER BY n")
]
counters = [list(r) for r in conn.execute("SELECT kind, last FROM id_counters ORDER BY kind")]
out = {
    "results": results,
    "rows": rows,
    "counters": counters,
    "kinds": [k.value for k in events.Kind],
    "levels": [lv.value for lv in events.Level],
    "id_subjects": {k: v.value for k, v in events.ID_SUBJECTS.items()},
    "name_subjects": sorted(events.NAME_SUBJECTS),
    "payload_str_max": events.PAYLOAD_STR_MAX,
}
json.dump(out, sys.stdout, ensure_ascii=True)
