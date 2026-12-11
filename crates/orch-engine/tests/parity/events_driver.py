"""Python side of the events parity test (crates/orch-engine/tests/events_parity.rs).

Reads a JSON list of cases ``[kind, level, subjects, payload, now]`` on stdin, runs the
frozen reference ``events.emit`` for each on a new database, and prints, as JSON, each
case's result (the event id, or "error" for a ValueError), every stored events row, and the
reference's kinds, levels and subject keys.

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
from orch.store import db  # noqa: E402

conn = db.open_db(sys.argv[2])
db.migrate(conn)
results: list[object] = []
for kind, level, subjects, payload, now in json.load(sys.stdin):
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
