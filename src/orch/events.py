"""Manager events (DESIGN §16.5).

Only the manager creates events; text written by a worker or an LLM never goes
in one. Subjects are manager-issued ids (G3, C00123, A221) or config names
such as an offering id; plan slugs and paths do not belong there. Payloads hold
kinds and numbers. They are still redacted and stripped of control characters
before they are stored, because a reason string can quote a CLI error.

P1a stores events and lists them (`orch events`, `orch top`). Batching and
delivery to the commander (§16.5 "묶어 보내기") are P1b.
"""

from __future__ import annotations

import json
import re
import time
from collections.abc import Mapping
from dataclasses import dataclass
from enum import StrEnum
from typing import Any

from orch import ids
from orch.redact import redact_obj
from orch.session import clean_text
from orch.store.db import Connection
from orch.store.repo import dumps, next_number


class Level(StrEnum):
    """§16.5 levels. P1a-DEFAULT: no separate 'urgent' level; a key leak is HIGH."""

    INFO = "info"
    WARN = "warn"
    HIGH = "high"

    @property
    def rank(self) -> int:
        return _LEVEL_ORDER.index(self)


_LEVEL_ORDER = (Level.INFO, Level.WARN, Level.HIGH)


class Kind(StrEnum):
    """Event kinds of P1a. New kinds are added here, never made up at a call site."""

    GOAL_ADDED = "goal_added"
    CARD_ADDED = "card_added"
    CARD_STATE = "card_state"
    ATTEMPT_STARTED = "attempt_started"
    ATTEMPT_FINISHED = "attempt_finished"
    CHECK_FAILED = "check_failed"
    VERDICT = "verdict"
    MERGED = "merged"
    MERGE_CONFLICT = "merge_conflict"
    HELD = "held"
    UNHELD = "unheld"
    PAUSED = "paused"
    RESUMED = "resumed"
    STOPPED = "stopped"
    OFFERING_DISABLED = "offering_disabled"
    OFFERING_EXHAUSTED = "offering_exhausted"
    ADMISSION_BLOCKED = "admission_blocked"
    SHED = "shed"
    POLICY_APPLIED = "policy_applied"
    LEAK_DETECTED = "leak_detected"
    MANAGER_STARTED = "manager_started"
    GOAL_STATE = "goal_state"  # goal ACTIVE, DONE or CANCELLED (W3 manager)
    CRED_ADDED = "cred_added"  # `orch cred add` told the manager (metadata only)
    OFFERING_ENABLED = "offering_enabled"
    INTEGRITY = "integrity"  # canonical repo integrity problem or recovery (§7.1)
    R2_UNAVAILABLE = "r2_unavailable"  # an enabled docker host's R2 backend could not be built
    R2_CLEANUP = "r2_cleanup"  # an R2 container or remote temp dir was not removed (WARN)
    # Owner decisions 2026-12-06; the payload's "about" names the case.
    PEER_REFUSED = "peer_refused"  # the human socket refused or limited a request (decision 2)
    CLI_VERSION = "cli_version"  # a CLI version followed, not followed or rolled back (decision 3)
    AGY_LOGIN = "agy_login"  # the manager's free `agy usage` login check (decision 5)
    # Code-enforcement round (2026-12-07, DB schema 3).
    SCOPE_VIOLATION = "scope_violation"  # a new (rule, path) at a collector snapshot (HIGH, DN-03)
    UNCOLLECTED_FILES = "uncollected_files"  # ignored files or nested .git left behind (DN-22)
    RECHECK_REUSED = "recheck_reused"  # a merge recheck reused the CHECKING report (DN-13)
    BASELINE = "baseline"  # main's full_test baseline stored; WARN when it blocks the repo (DN-13)
    R2_PREFLIGHT = "r2_preflight"  # an R2 place's readiness check result changed (DN-19)
    R2_PLACE = "r2_place"  # a place's breaker opened or closed; payload "state" down|up (DN-21)
    R2_IMAGE_PROBE = "r2_image_probe"  # import-shadow names measured on an R2 image (DN-32)
    SOURCE_REPO = "source_repo"  # the person's repo and the canonical main differ (DN-09)
    CRED_EXPIRING = "cred_expiring"  # the setup-token nears its one-year end (HIGH, DN-11)
    PERMISSIONS = "permissions"  # a private dir's mode was tightened or a root refused (DN-37)


#: P1a-DEFAULT: the fixed set of subject keys below; anything else is a ValueError.
#: Subject keys that must hold a manager id of the matching kind (§16.5).
ID_SUBJECTS: dict[str, ids.Kind] = {
    "repo": ids.Kind.REPO,
    "goal": ids.Kind.GOAL,
    "card": ids.Kind.CARD,
    "lineage": ids.Kind.LINEAGE,
    "attempt": ids.Kind.ATTEMPT,
    "verdict": ids.Kind.VERDICT,
    "merge": ids.Kind.MERGE,
}
#: Subject keys holding a config name: offering id, host id, vendor, limit owner, stop scope.
NAME_SUBJECTS = frozenset({"offering", "host", "vendor", "limit_owner", "scope"})
_NAME_RE = re.compile(r"^[A-Za-z0-9_.:\-]{1,128}$")

#: P1a-DEFAULT: one payload string is cut to this many characters. Events are
#: one-line summaries (§16.5 "id·종류·숫자만"); details live in logs.
PAYLOAD_STR_MAX = 1000


@dataclass(frozen=True, kw_only=True)
class EventRecord:
    id: str  # "E12"
    ts: float
    kind: Kind
    level: Level
    subject_ids: dict[str, str]
    payload: dict[str, Any]


def _check_subjects(subject_ids: Mapping[str, str]) -> dict[str, str]:
    out: dict[str, str] = {}
    for key, value in subject_ids.items():
        if not isinstance(value, str):
            raise ValueError(f"event subject {key!r} must be a string")
        if key in ID_SUBJECTS:
            if not ids.is_id(value, ID_SUBJECTS[key]):
                raise ValueError(f"event subject {key!r} is not a {ID_SUBJECTS[key].name.lower()} id")
        elif key in NAME_SUBJECTS:
            if not _NAME_RE.match(value):
                raise ValueError(f"event subject {key!r} is not a config name")
        else:
            raise ValueError(f"unknown event subject {key!r}")
        out[key] = value
    return out


def _clean(obj: Any) -> Any:
    """Strip control/bidi characters and mask secrets in every string (keys too)."""
    if isinstance(obj, str):
        text = clean_text(obj)
        if len(text) > PAYLOAD_STR_MAX:
            text = text[:PAYLOAD_STR_MAX] + "…"
        return text
    if isinstance(obj, Mapping):
        return {_clean(str(k)): _clean(v) for k, v in obj.items()}
    if isinstance(obj, list | tuple | set | frozenset):
        return [_clean(v) for v in obj]
    if obj is None or isinstance(obj, bool | int | float):
        return obj
    return _clean(str(obj))


def emit(
    conn: Connection,
    kind: Kind | str,
    level: Level | str,
    *,
    subject_ids: Mapping[str, str] | None = None,
    payload: Mapping[str, Any] | None = None,
    now: float | None = None,
) -> str:
    """Store one event and return its id ("E1", ...).

    Runs in ``with conn:``, so it joins a caller's transaction: a state change
    and its event commit together.
    """
    kind = Kind(kind)
    level = Level(level)
    subjects = _check_subjects(subject_ids or {})
    body = _clean(redact_obj(dict(payload or {})))
    with conn:
        n = next_number(conn, ids.Kind.EVENT)
        eid = ids.format_id(ids.Kind.EVENT, n)
        conn.execute(
            "INSERT INTO events(n, id, ts, kind, level, subject_ids, payload) VALUES (?, ?, ?, ?, ?, ?, ?)",
            (
                n,
                eid,
                time.time() if now is None else now,
                kind.value,
                level.value,
                dumps(subjects),
                dumps(body),
            ),
        )
    return eid


def _record(row: Any) -> EventRecord:
    return EventRecord(
        id=row["id"],
        ts=row["ts"],
        kind=Kind(row["kind"]),
        level=Level(row["level"]),
        subject_ids=json.loads(row["subject_ids"]),
        payload=json.loads(row["payload"]),
    )


def list_events(
    conn: Connection,
    *,
    since_id: str | None = None,
    level: Level | str | None = None,
    limit: int = 200,
) -> list[EventRecord]:
    """Events in id order.

    ``since_id``: only events after it (for `orch events -f`). Without it, the
    latest ``limit`` events. ``level``: that level and above, as in
    `orch events --level warn|high` (§19.3; P1a-DEFAULT: 'and above').
    """
    where, args = ["1=1"], []
    if since_id is not None:
        _, n = ids.parse_id(since_id, ids.Kind.EVENT)
        where.append("n > ?")
        args.append(n)
    if level is not None:
        lv = Level(level)
        allowed = [x.value for x in _LEVEL_ORDER if x.rank >= lv.rank]
        where.append("level IN (" + ",".join("?" * len(allowed)) + ")")
        args += allowed
    cond = " AND ".join(where)
    if since_id is not None:
        sql = f"SELECT * FROM events WHERE {cond} ORDER BY n ASC LIMIT ?"
    else:
        sql = f"SELECT * FROM (SELECT * FROM events WHERE {cond} ORDER BY n DESC LIMIT ?) ORDER BY n ASC"
    return [_record(r) for r in conn.execute(sql, [*args, int(limit)])]
