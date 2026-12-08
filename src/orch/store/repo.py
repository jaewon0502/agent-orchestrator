"""Typed DAO functions over the P1a schema (DESIGN §2.2).

Plain SQL, no ORM. Every function takes a :class:`orch.store.db.Connection`;
every write runs inside ``with conn:``, which nests (see orch.store.db), so a
caller can group several writes into one transaction. Functions do not check
who calls them: the manager is the only writer by convention (P1a decision).

Times are float epoch seconds. Write functions take ``now`` so tests inject a
clock; ``None`` means ``time.time()``.
"""

from __future__ import annotations

import hashlib
import json
import sqlite3
import time
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import asdict, dataclass, field, replace
from enum import StrEnum
from typing import Any

from orch import ids
from orch import problem_codes as pc
from orch.model import (
    TERMINAL_CARD_STATES,
    Acceptance,
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    CheckOutcome,
    CheckPurpose,
    Diversity,
    DoneCriterion,
    Effect,
    Expect,
    Finding,
    Goal,
    GoalState,
    HoldFingerprint,
    HoldKind,
    MergeStatus,
    NoticeKind,
    Offering,
    R2PreflightStage,
    Repo,
    RoleName,
    Size,
    Verdict,
    VerdictValue,
)
from orch.store.db import Connection
from orch.types import Outcome


def _now(now: float | None) -> float:
    return time.time() if now is None else float(now)


def dumps(obj: Any) -> str:
    """Canonical JSON: sorted keys, no whitespace, non-ASCII kept."""
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def _in(values: Iterable[str]) -> tuple[str, list[str]]:
    vals = [str(v) for v in values]
    return "(" + ",".join("?" * len(vals)) + ")", vals


def _require_row(cur_rowcount: int, what: str, key: str) -> None:
    if cur_rowcount == 0:
        raise KeyError(f"{what} {key} not found")


def _col(row: Any, name: str) -> Any:
    """A column added by a later schema, None on a row read from an older DB: a read-only
    reader (the CLI) may open a DB the manager has not migrated yet."""
    return row[name] if name in row.keys() else None


def _no_table(e: sqlite3.OperationalError) -> bool:
    """The table does not exist yet: a read-only reader on a DB from before schema 3."""
    return "no such table" in str(e)


def _json_or_none(text: Any) -> Any:
    if not isinstance(text, str) or not text:
        return None
    try:
        return json.loads(text)
    except ValueError:
        return None


# ---------------------------------------------------------------------------
# Ids (§3.1 v4: the manager issues every id)


def next_number(conn: Connection, kind: ids.Kind) -> int:
    """Next counter value for ``kind``. Transactional, so numbers never repeat."""
    with conn:
        conn.execute(
            "INSERT INTO id_counters(kind, last) VALUES (?, 1) "
            "ON CONFLICT(kind) DO UPDATE SET last = last + 1",
            (kind.value,),
        )
        row = conn.execute("SELECT last FROM id_counters WHERE kind = ?", (kind.value,)).fetchone()
    return int(row[0])


def next_id(conn: Connection, kind: ids.Kind) -> str:
    return ids.format_id(kind, next_number(conn, kind))


# ---------------------------------------------------------------------------
# CardSpec <-> JSON (cards.spec column)


def spec_to_json(spec: CardSpec) -> str:
    return dumps(asdict(spec))


def _acceptance(v: Any) -> Acceptance | None:
    if v is None:
        return None
    return Acceptance(card=str(v["card"]), paths=tuple(v["paths"]), test_ids=tuple(v["test_ids"]))


def _criterion(v: Mapping[str, Any]) -> DoneCriterion:
    return DoneCriterion(
        runner=str(v["runner"]),
        argv=tuple(v["argv"]),
        expect=Expect(**v.get("expect", {})),
    )


_SPEC_FIELDS: dict[str, Any] = {
    "slug": str,
    "kind": CardKind,
    "title": str,
    "instructions": str,
    "depends_on": tuple,
    "owns_paths": tuple,
    "acceptance": _acceptance,
    "done_criteria": lambda v: tuple(_criterion(c) for c in v),
    "size_planned": Size,
    "effect_request": Effect,
    "untrusted_inputs": bool,
    "timeout_min": int,
    "context_files": tuple,
    "milestone": lambda v: v,
    "artifact_out_est_gb": lambda v: None if v is None else float(v),
    "input_refs": tuple,
    "end_to_end": bool,
}


def spec_from_dict(d: Mapping[str, Any]) -> CardSpec:
    """Inverse of ``asdict(spec)``. Missing keys take the dataclass defaults."""
    return CardSpec(**{k: conv(d[k]) for k, conv in _SPEC_FIELDS.items() if k in d})


def spec_from_json(text: str) -> CardSpec:
    return spec_from_dict(json.loads(text))


# ---------------------------------------------------------------------------
# Repos


def _repo(row: Any) -> Repo:
    return Repo(
        id=row["id"],
        source_path=row["source_path"],
        canonical_path=row["canonical_path"],
        default_branch=row["default_branch"],
        remote_url=row["remote_url"],
        public=None if row["public"] is None else bool(row["public"]),
    )


def insert_repo(conn: Connection, repo: Repo, *, now: float | None = None) -> None:
    with conn:
        conn.execute(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, remote_url, public, "
            "created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            (
                repo.id,
                repo.source_path,
                repo.canonical_path,
                repo.default_branch,
                repo.remote_url,
                None if repo.public is None else int(repo.public),
                _now(now),
            ),
        )


def get_repo(conn: Connection, repo_id: str) -> Repo | None:
    row = conn.execute("SELECT * FROM repos WHERE id = ?", (repo_id,)).fetchone()
    return _repo(row) if row else None


def repo_by_source_path(conn: Connection, source_path: str) -> Repo | None:
    row = conn.execute("SELECT * FROM repos WHERE source_path = ?", (source_path,)).fetchone()
    return _repo(row) if row else None


def list_repos(conn: Connection) -> list[Repo]:
    return [_repo(r) for r in conn.execute("SELECT * FROM repos ORDER BY rowid")]


# ---------------------------------------------------------------------------
# Goals


def _goal(row: Any) -> Goal:
    return Goal(
        id=row["id"],
        repo_id=row["repo_id"],
        prompt=row["prompt"],
        state=GoalState(row["state"]),
        milestone=row["milestone"],
        allowed_effects=tuple(Effect(e) for e in json.loads(row["allowed_effects"])),
        created_at=row["created_at"],
    )


def insert_goal(conn: Connection, goal: Goal, *, now: float | None = None) -> None:
    t = _now(now)
    with conn:
        conn.execute(
            "INSERT INTO goals(id, repo_id, prompt, state, milestone, allowed_effects, created_at, "
            "updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                goal.id,
                goal.repo_id,
                goal.prompt,
                GoalState(goal.state).value,
                goal.milestone,
                dumps([Effect(e).value for e in goal.allowed_effects]),
                goal.created_at or t,
                t,
            ),
        )


def get_goal(conn: Connection, goal_id: str) -> Goal | None:
    row = conn.execute("SELECT * FROM goals WHERE id = ?", (goal_id,)).fetchone()
    return _goal(row) if row else None


def list_goals(
    conn: Connection, *, repo_id: str | None = None, states: Iterable[GoalState] | None = None
) -> list[Goal]:
    sql, args = "SELECT * FROM goals WHERE 1=1", []
    if repo_id is not None:
        sql += " AND repo_id = ?"
        args.append(repo_id)
    if states is not None:
        ph, vals = _in(GoalState(s).value for s in states)
        sql += f" AND state IN {ph}"
        args += vals
    return [_goal(r) for r in conn.execute(sql + " ORDER BY rowid", args)]


def set_goal_state(conn: Connection, goal_id: str, state: GoalState, *, now: float | None = None) -> None:
    with conn:
        cur = conn.execute(
            "UPDATE goals SET state = ?, updated_at = ? WHERE id = ?",
            (GoalState(state).value, _now(now), goal_id),
        )
        _require_row(cur.rowcount, "goal", goal_id)


# ---------------------------------------------------------------------------
# Cards (§3.1)


def _card(row: Any) -> Card:
    return Card(
        id=row["id"],
        goal_id=row["goal_id"],
        repo_id=row["repo_id"],
        lineage_id=row["lineage_id"],
        spec=spec_from_json(row["spec"]),
        state=CardState(row["state"]),
        acceptance_ref=row["acceptance_ref"],
        acceptance_hashes=tuple((p, h) for p, h in json.loads(row["acceptance_hashes"])),
        hold_reason=row["hold_reason"],
        created_at=row["created_at"],
        hold_kind=_hold_kind(_col(row, "hold_kind")),
    )


def _hold_kind(value: Any) -> HoldKind | None:
    try:
        return HoldKind(value) if value is not None else None
    except ValueError:  # a kind from a newer program: shown as unknown, not an error
        return None


def insert_cards(conn: Connection, cards: Sequence[Card], *, now: float | None = None) -> None:
    """Insert cards and their ``card_deps`` rows in one transaction.

    ``spec.depends_on`` must already hold card ids (§3.1 v4). A dependency may
    point at a card of the same batch or at an existing card; anything else
    fails the foreign key and nothing of the batch is stored.
    """
    t = _now(now)
    with conn:
        for c in cards:
            conn.execute(
                "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, "
                "acceptance_ref, acceptance_hashes, hold_reason, created_at, updated_at, hold_kind) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    c.id,
                    c.goal_id,
                    c.repo_id,
                    c.lineage_id,
                    c.spec.slug,
                    CardKind(c.spec.kind).value,
                    spec_to_json(c.spec),
                    CardState(c.state).value,
                    c.acceptance_ref,
                    dumps([list(p) for p in c.acceptance_hashes]),
                    c.hold_reason,
                    c.created_at or t,
                    t,
                    None if c.hold_kind is None else HoldKind(c.hold_kind).value,
                ),
            )
        for c in cards:
            for dep in c.spec.depends_on:
                conn.execute("INSERT INTO card_deps(card_id, depends_on) VALUES (?, ?)", (c.id, dep))


def get_card(conn: Connection, card_id: str) -> Card | None:
    row = conn.execute("SELECT * FROM cards WHERE id = ?", (card_id,)).fetchone()
    return _card(row) if row else None


def list_cards(
    conn: Connection,
    *,
    goal_id: str | None = None,
    repo_id: str | None = None,
    lineage_id: str | None = None,
    states: Iterable[CardState] | None = None,
) -> list[Card]:
    sql, args = "SELECT * FROM cards WHERE 1=1", []
    for col, val in (("goal_id", goal_id), ("repo_id", repo_id), ("lineage_id", lineage_id)):
        if val is not None:
            sql += f" AND {col} = ?"
            args.append(val)
    if states is not None:
        ph, vals = _in(CardState(s).value for s in states)
        sql += f" AND state IN {ph}"
        args += vals
    return [_card(r) for r in conn.execute(sql + " ORDER BY rowid", args)]


def card_dependencies(conn: Connection, card_id: str) -> list[str]:
    rows = conn.execute("SELECT depends_on FROM card_deps WHERE card_id = ? ORDER BY rowid", (card_id,))
    return [r[0] for r in rows]


def card_dependents(conn: Connection, card_id: str) -> list[str]:
    rows = conn.execute("SELECT card_id FROM card_deps WHERE depends_on = ? ORDER BY rowid", (card_id,))
    return [r[0] for r in rows]


def set_card_state(
    conn: Connection,
    card_id: str,
    state: CardState,
    *,
    expect: CardState | Iterable[CardState] | None = None,
    now: float | None = None,
) -> bool:
    """Set a card's state. With ``expect`` it is a compare-and-set: returns False
    when the current state is not one of ``expect``. Without it a missing card
    raises KeyError."""
    sql = "UPDATE cards SET state = ?, updated_at = ? WHERE id = ?"
    args: list[Any] = [CardState(state).value, _now(now), card_id]
    if expect is not None:
        exp = [expect] if isinstance(expect, str) else list(expect)
        ph, vals = _in(CardState(s).value for s in exp)
        sql += f" AND state IN {ph}"
        args += vals
    with conn:
        cur = conn.execute(sql, args)
    if expect is None:
        _require_row(cur.rowcount, "card", card_id)
    return cur.rowcount == 1


def set_acceptance(
    conn: Connection,
    card_id: str,
    ref: str,
    hashes: Iterable[tuple[str, str]],
    *,
    now: float | None = None,
) -> None:
    """Record the pinned acceptance ref and per-file sha256 (§3.1 v4)."""
    with conn:
        cur = conn.execute(
            "UPDATE cards SET acceptance_ref = ?, acceptance_hashes = ?, updated_at = ? WHERE id = ?",
            (ref, dumps([[p, h] for p, h in sorted(hashes)]), _now(now), card_id),
        )
        _require_row(cur.rowcount, "card", card_id)


def hold_card(
    conn: Connection,
    card_id: str,
    reason: str,
    *,
    kind: HoldKind | None = None,
    fingerprint: HoldFingerprint | None = None,
    facts: Mapping[str, Any] | None = None,
    now: float | None = None,
) -> bool:
    """Hold a card (§5 three strikes, §11.1 blocked attempt). Terminal cards stay as they are.

    ``kind``: why (schema 3); None keeps the behaviour from before hold kinds.
    ``fingerprint``: what was true for a ``CARD_PROBLEM`` hold (owner decision 2026-12-07).
    ``facts``: manager facts shown with the hold, e.g. the check report of a blocked
    attempt whose checks passed (DN-17). A new hold replaces all three.
    """
    ph, vals = _in(s.value for s in TERMINAL_CARD_STATES)
    with conn:
        cur = conn.execute(
            "UPDATE cards SET state = ?, hold_reason = ?, hold_kind = ?, hold_fingerprint = ?, "
            f"hold_facts = ?, updated_at = ? WHERE id = ? AND state NOT IN {ph}",
            [
                CardState.HELD.value,
                reason,
                None if kind is None else HoldKind(kind).value,
                None if fingerprint is None else dumps(_fingerprint_to_dict(fingerprint)),
                None if facts is None else dumps(dict(facts)),
                _now(now),
                card_id,
                *vals,
            ],
        )
    return cur.rowcount == 1


def card_spec_sha256(spec: CardSpec) -> str:
    """sha256 of the stored card spec JSON: the 'card file' part of a ``HoldFingerprint``."""
    return hashlib.sha256(spec_to_json(spec).encode("utf-8")).hexdigest()


def _fingerprint_to_dict(fp: HoldFingerprint) -> dict[str, Any]:
    d = asdict(fp)
    d["r2_images"] = [list(p) for p in fp.r2_images]
    return d


def fingerprint_from_dict(d: Any) -> HoldFingerprint | None:
    """Inverse of the stored fingerprint JSON; None when missing or malformed."""
    if not isinstance(d, Mapping) or not isinstance(d.get("spec_sha256"), str):
        return None
    try:
        return HoldFingerprint(
            spec_sha256=d["spec_sha256"],
            base_tree=d.get("base_tree"),
            policy_hash=d.get("policy_hash"),
            acceptance_ref=d.get("acceptance_ref"),
            r2_images=tuple(sorted((str(h), str(i)) for h, i in d.get("r2_images") or ())),
        )
    except (TypeError, ValueError):
        return None


@dataclass(frozen=True, kw_only=True)
class CardHold:
    """The hold of a HELD card (schema 3 columns; all None on a row held before them)."""

    card_id: str
    reason: str | None
    kind: HoldKind | None
    fingerprint: HoldFingerprint | None
    facts: dict[str, Any] | None


def card_hold(conn: Connection, card_id: str) -> CardHold | None:
    """The hold of ``card_id``, or None when the card is missing or not HELD."""
    row = conn.execute("SELECT * FROM cards WHERE id = ?", (card_id,)).fetchone()
    if row is None or row["state"] != CardState.HELD.value:
        return None
    facts = _json_or_none(_col(row, "hold_facts"))
    return CardHold(
        card_id=row["id"],
        reason=row["hold_reason"],
        kind=_hold_kind(_col(row, "hold_kind")),
        fingerprint=fingerprint_from_dict(_json_or_none(_col(row, "hold_fingerprint"))),
        facts=facts if isinstance(facts, dict) else None,
    )


def unhold_card(
    conn: Connection,
    card_id: str,
    *,
    to_state: CardState | None = None,
    now: float | None = None,
) -> bool:
    """Release a held card. P1a-DEFAULT: it goes back to WAITING and the scheduler
    re-checks dependencies before READY. Without ``to_state``, a card whose
    acceptance tests are already pinned (``acceptance_ref`` set: the goal's
    end-to-end card held at merge time) goes back to PINNED instead: its pin is
    immutable, so a new test attempt could never pin again, and from PINNED the
    merge queue takes it up again (§3.1). The hold kind, fingerprint and facts go too."""
    cleared = "hold_reason = NULL, hold_kind = NULL, hold_fingerprint = NULL, hold_facts = NULL"
    with conn:
        if to_state is None:
            cur = conn.execute(
                "UPDATE cards SET state = CASE WHEN acceptance_ref IS NOT NULL THEN ? ELSE ? END, "
                f"{cleared}, updated_at = ? WHERE id = ? AND state = ?",
                (
                    CardState.PINNED.value,
                    CardState.WAITING.value,
                    _now(now),
                    card_id,
                    CardState.HELD.value,
                ),
            )
        else:
            cur = conn.execute(
                f"UPDATE cards SET state = ?, {cleared}, updated_at = ? WHERE id = ? AND state = ?",
                (CardState(to_state).value, _now(now), card_id, CardState.HELD.value),
            )
    return cur.rowcount == 1


# ---------------------------------------------------------------------------
# Lineages (§3.1 lineage_id, §5 three strikes)


@dataclass(frozen=True, kw_only=True)
class Lineage:
    id: str  # "L1"
    repo_id: str
    owns_paths: tuple[str, ...]
    test_ids: tuple[str, ...]
    strikes: int  # consecutive failures that count (§5)
    superseded_streak: int  # consecutive superseded attempts (§5 v2)
    held: bool
    hold_reason: str | None
    created_at: float
    updated_at: float


def _lineage(row: Any) -> Lineage:
    return Lineage(
        id=row["id"],
        repo_id=row["repo_id"],
        owns_paths=tuple(json.loads(row["owns_paths"])),
        test_ids=tuple(json.loads(row["test_ids"])),
        strikes=row["strikes"],
        superseded_streak=row["superseded_streak"],
        held=bool(row["held"]),
        hold_reason=row["hold_reason"],
        created_at=row["created_at"],
        updated_at=row["updated_at"],
    )


def create_lineage(
    conn: Connection,
    repo_id: str,
    *,
    owns_paths: Iterable[str] = (),
    test_ids: Iterable[str] = (),
    now: float | None = None,
) -> str:
    t = _now(now)
    with conn:
        lid = next_id(conn, ids.Kind.LINEAGE)
        conn.execute(
            "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?)",
            (lid, repo_id, dumps(list(owns_paths)), dumps(list(test_ids)), t, t),
        )
    return lid


def get_lineage(conn: Connection, lineage_id: str) -> Lineage | None:
    row = conn.execute("SELECT * FROM lineages WHERE id = ?", (lineage_id,)).fetchone()
    return _lineage(row) if row else None


def list_lineages(conn: Connection, repo_id: str, *, held: bool | None = None) -> list[Lineage]:
    """Every lineage of a repo with its paths and test ids: the input of the
    overlap check that attaches a new card to a lineage (§3.1)."""
    sql, args = "SELECT * FROM lineages WHERE repo_id = ?", [repo_id]
    if held is not None:
        sql += " AND held = ?"
        args.append(int(held))
    return [_lineage(r) for r in conn.execute(sql + " ORDER BY rowid", args)]


def extend_lineage(
    conn: Connection,
    lineage_id: str,
    *,
    owns_paths: Iterable[str] = (),
    test_ids: Iterable[str] = (),
    now: float | None = None,
) -> Lineage:
    """Add paths and test ids of a card attached to an existing lineage (union, order kept)."""
    with conn:
        cur = get_lineage(conn, lineage_id)
        if cur is None:
            raise KeyError(f"lineage {lineage_id} not found")
        paths = list(dict.fromkeys([*cur.owns_paths, *owns_paths]))
        tids = list(dict.fromkeys([*cur.test_ids, *test_ids]))
        conn.execute(
            "UPDATE lineages SET owns_paths = ?, test_ids = ?, updated_at = ? WHERE id = ?",
            (dumps(paths), dumps(tids), _now(now), lineage_id),
        )
        out = get_lineage(conn, lineage_id)
    assert out is not None
    return out


def _bump(conn: Connection, lineage_id: str, column: str, now: float | None) -> int:
    with conn:
        cur = conn.execute(
            f"UPDATE lineages SET {column} = {column} + 1, updated_at = ? WHERE id = ?",
            (_now(now), lineage_id),
        )
        _require_row(cur.rowcount, "lineage", lineage_id)
        row = conn.execute(f"SELECT {column} FROM lineages WHERE id = ?", (lineage_id,)).fetchone()
    return int(row[0])


def _zero(conn: Connection, lineage_id: str, column: str, now: float | None) -> None:
    with conn:
        cur = conn.execute(
            f"UPDATE lineages SET {column} = 0, updated_at = ? WHERE id = ?", (_now(now), lineage_id)
        )
        _require_row(cur.rowcount, "lineage", lineage_id)


@dataclass(frozen=True, kw_only=True)
class StrikeRecord:
    """One counted failure of a lineage (schema 3, lineage_strikes; DN-30)."""

    id: int
    lineage_id: str
    #: Card that got the strike; None on a strike counted before schema 3 (who got it is
    #: unknown: P1a-DEFAULT, any merge or pin in the lineage may reset it, as before).
    card_id: str | None
    test_ids: tuple[str, ...]  # that card's acceptance test ids when it got the strike
    attempt_id: str | None
    verdict_id: str | None
    reason: str | None
    created_at: float
    cleared_at: float | None


def _strike(row: Any) -> StrikeRecord:
    return StrikeRecord(
        id=row["id"],
        lineage_id=row["lineage_id"],
        card_id=row["card_id"],
        test_ids=tuple(json.loads(row["test_ids"])),
        attempt_id=row["attempt_id"],
        verdict_id=row["verdict_id"],
        reason=row["reason"],
        created_at=row["created_at"],
        cleared_at=row["cleared_at"],
    )


def add_strike(
    conn: Connection,
    lineage_id: str,
    *,
    card_id: str | None = None,
    test_ids: Iterable[str] = (),
    attempt_id: str | None = None,
    verdict_id: str | None = None,
    reason: str | None = None,
    now: float | None = None,
) -> int:
    """Count one failure that counts (§5); returns the new streak.

    Schema 3 also records who got it (DN-30). ``lineages.strikes`` always equals the
    lineage's open ``lineage_strikes`` rows.
    """
    t = _now(now)
    with conn:
        n = _bump(conn, lineage_id, "strikes", t)  # KeyError for a missing lineage, as before
        conn.execute(
            "INSERT INTO lineage_strikes(lineage_id, card_id, test_ids, attempt_id, verdict_id, reason, "
            "created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            (lineage_id, card_id, dumps(list(test_ids)), attempt_id, verdict_id, reason, t),
        )
    return n


def _clear_strike_rows(conn: Connection, lineage_id: str, t: float) -> None:
    conn.execute(
        "UPDATE lineage_strikes SET cleared_at = ? WHERE lineage_id = ? AND cleared_at IS NULL",
        (t, lineage_id),
    )


def reset_strikes(conn: Connection, lineage_id: str, *, now: float | None = None) -> None:
    """Restart the streak: the counter goes to 0 and every open strike row is cleared."""
    t = _now(now)
    with conn:
        _zero(conn, lineage_id, "strikes", t)
        _clear_strike_rows(conn, lineage_id, t)


def clear_strikes(
    conn: Connection, lineage_id: str, strike_ids: Iterable[int], *, now: float | None = None
) -> int:
    """Clear the given open strike rows of a lineage (DN-30: the ones a merge or pin
    answered) and set ``lineages.strikes`` to the rows still open, in one transaction.
    Returns the rows cleared."""
    t = _now(now)
    ids = sorted({int(i) for i in strike_ids})
    if not ids:
        return 0
    with conn:
        marks = ",".join("?" * len(ids))
        cur = conn.execute(
            f"UPDATE lineage_strikes SET cleared_at = ? WHERE lineage_id = ? AND cleared_at IS NULL "
            f"AND id IN ({marks})",
            (t, lineage_id, *ids),
        )
        left = conn.execute(
            "SELECT count(*) FROM lineage_strikes WHERE lineage_id = ? AND cleared_at IS NULL", (lineage_id,)
        ).fetchone()[0]
        conn.execute("UPDATE lineages SET strikes = ?, updated_at = ? WHERE id = ?", (left, t, lineage_id))
    return cur.rowcount


def open_strikes(conn: Connection, lineage_id: str) -> list[StrikeRecord]:
    """The strikes of the current streak, oldest first (DN-30 decides from these whether
    a merge or pin resets the streak)."""
    rows = conn.execute(
        "SELECT * FROM lineage_strikes WHERE lineage_id = ? AND cleared_at IS NULL ORDER BY id",
        (lineage_id,),
    )
    return [_strike(r) for r in rows]


def add_superseded(conn: Connection, lineage_id: str, *, now: float | None = None) -> int:
    return _bump(conn, lineage_id, "superseded_streak", now)


def reset_superseded(conn: Connection, lineage_id: str, *, now: float | None = None) -> None:
    _zero(conn, lineage_id, "superseded_streak", now)


def hold_lineage(conn: Connection, lineage_id: str, reason: str, *, now: float | None = None) -> None:
    with conn:
        cur = conn.execute(
            "UPDATE lineages SET held = 1, hold_reason = ?, updated_at = ? WHERE id = ?",
            (reason, _now(now), lineage_id),
        )
        _require_row(cur.rowcount, "lineage", lineage_id)


def unhold_lineage(conn: Connection, lineage_id: str, *, now: float | None = None) -> None:
    """Release a hold. The failure counter restarts (§19.3 `orch unhold`).

    P1a-DEFAULT: the superseded streak restarts too.
    """
    t = _now(now)
    with conn:
        cur = conn.execute(
            "UPDATE lineages SET held = 0, hold_reason = NULL, strikes = 0, superseded_streak = 0, "
            "updated_at = ? WHERE id = ?",
            (t, lineage_id),
        )
        _require_row(cur.rowcount, "lineage", lineage_id)
        _clear_strike_rows(conn, lineage_id, t)


# ---------------------------------------------------------------------------
# Attempts (§5, §7.3)


@dataclass(frozen=True, kw_only=True)
class AttemptUsage:
    """Usage totals of one attempt (§12). Per-call rows go to the ledger."""

    served_model: str | None = None
    tokens_in: int = 0
    tokens_out: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    usd_est: float | None = None


def _attempt(row: Any) -> AttemptRecord:
    return AttemptRecord(
        id=row["id"],
        card_id=row["card_id"],
        lineage_id=row["lineage_id"],
        role=RoleName(row["role"]),
        offering_id=row["offering_id"],
        host_id=row["host_id"],
        base_sha=row["base_sha"],
        start_tree=row["start_tree"],
        started_at=row["started_at"],
        ended_at=row["ended_at"],
        outcome=None if row["outcome"] is None else Outcome(row["outcome"]),
        reason=row["reason"],
        result_tree=row["result_tree"],
        pgid=row["pgid"],
        counts_as_failure=bool(row["counts_as_failure"]),
        content_id=_col(row, "content_id"),
        size_actual=_size(_col(row, "size_actual")),
    )


def _size(value: Any) -> Size | None:
    try:
        return Size(value) if value is not None else None
    except ValueError:
        return None


def insert_attempt(conn: Connection, rec: AttemptRecord) -> None:
    with conn:
        conn.execute(
            "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, "
            "start_tree, started_at, ended_at, outcome, reason, result_tree, pgid, counts_as_failure, "
            "content_id, size_actual) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                rec.id,
                rec.card_id,
                rec.lineage_id,
                RoleName(rec.role).value,
                rec.offering_id,
                rec.host_id,
                rec.base_sha,
                rec.start_tree,
                rec.started_at,
                rec.ended_at,
                None if rec.outcome is None else Outcome(rec.outcome).value,
                rec.reason,
                rec.result_tree,
                rec.pgid,
                int(rec.counts_as_failure),
                rec.content_id or None,
                None if rec.size_actual is None else Size(rec.size_actual).value,
            ),
        )


def get_attempt(conn: Connection, attempt_id: str) -> AttemptRecord | None:
    row = conn.execute("SELECT * FROM attempts WHERE id = ?", (attempt_id,)).fetchone()
    return _attempt(row) if row else None


def set_attempt_pgid(conn: Connection, attempt_id: str, pgid: int) -> None:
    with conn:
        cur = conn.execute("UPDATE attempts SET pgid = ? WHERE id = ?", (pgid, attempt_id))
        _require_row(cur.rowcount, "attempt", attempt_id)


def finish_attempt(
    conn: Connection,
    attempt_id: str,
    *,
    outcome: Outcome,
    reason: str | None = None,
    result_tree: str | None = None,
    counts_as_failure: bool = False,
    usage: AttemptUsage | None = None,
    ended_at: float | None = None,
) -> bool:
    """Close a running attempt with exactly one outcome (§5).

    Returns False when the attempt already ended, so the watchdog and the
    collector cannot both finish it.
    """
    u = usage or AttemptUsage()
    with conn:
        cur = conn.execute(
            "UPDATE attempts SET ended_at = ?, outcome = ?, reason = ?, result_tree = ?, "
            "counts_as_failure = ?, served_model = ?, tokens_in = ?, tokens_out = ?, "
            "cache_read_tokens = ?, cache_write_tokens = ?, usd_est = ? "
            "WHERE id = ? AND ended_at IS NULL",
            (
                _now(ended_at),
                Outcome(outcome).value,
                reason,
                result_tree,
                int(counts_as_failure),
                u.served_model,
                u.tokens_in,
                u.tokens_out,
                u.cache_read_tokens,
                u.cache_write_tokens,
                u.usd_est,
                attempt_id,
            ),
        )
    return cur.rowcount == 1


def attempt_usage(conn: Connection, attempt_id: str) -> AttemptUsage | None:
    row = conn.execute("SELECT * FROM attempts WHERE id = ?", (attempt_id,)).fetchone()
    if row is None:
        return None
    return AttemptUsage(
        served_model=row["served_model"],
        tokens_in=row["tokens_in"] or 0,
        tokens_out=row["tokens_out"] or 0,
        cache_read_tokens=row["cache_read_tokens"] or 0,
        cache_write_tokens=row["cache_write_tokens"] or 0,
        usd_est=row["usd_est"],
    )


def list_running_attempts(conn: Connection) -> list[AttemptRecord]:
    rows = conn.execute("SELECT * FROM attempts WHERE ended_at IS NULL ORDER BY started_at, rowid")
    return [_attempt(r) for r in rows]


def list_attempts_for_card(conn: Connection, card_id: str) -> list[AttemptRecord]:
    rows = conn.execute("SELECT * FROM attempts WHERE card_id = ? ORDER BY started_at, rowid", (card_id,))
    return [_attempt(r) for r in rows]


def _set_attempt_column(conn: Connection, attempt_id: str, column: str, value: Any) -> None:
    with conn:
        cur = conn.execute(f"UPDATE attempts SET {column} = ? WHERE id = ?", (value, attempt_id))
        _require_row(cur.rowcount, "attempt", attempt_id)


def set_attempt_content_id(conn: Connection, attempt_id: str, content_id: str | None) -> None:
    """Record ``gitops.content_id`` of the attempt's change (DN-01), computed with the same
    exclusions as the judge (build card: its test card's pinned paths)."""
    _set_attempt_column(conn, attempt_id, "content_id", content_id or None)


def set_attempt_size(conn: Connection, attempt_id: str, size: Size | None) -> None:
    """Record ``sizing.actual_size`` of the attempt's change, computed once (DN-40)."""
    _set_attempt_column(conn, attempt_id, "size_actual", None if size is None else Size(size).value)


def set_attempt_agy_429(conn: Connection, attempt_id: str, quota_left: bool | None) -> None:
    """An agy attempt that ended with 429 (DN-12): True when `agy usage` showed quota left
    (a content-block suspect), False when the quota was spent, None when not known."""
    value = None if quota_left is None else int(quota_left)
    _set_attempt_column(conn, attempt_id, "agy_429_quota_left", value)


def agy_429_quota_left_count(conn: Connection, card_id: str, *, before_attempt: str | None = None) -> int:
    """``classify.Facts.prior_content_blocks_same_card`` (DN-12): this card's agy attempts
    and judge runs that ended with 429 while quota was left. ``before_attempt``: leave
    out that attempt's own row (the attempt being classified)."""
    sql = "SELECT COUNT(*) FROM attempts WHERE card_id = ? AND agy_429_quota_left = 1"
    args: list[Any] = [card_id]
    if before_attempt is not None:
        sql += " AND id != ?"
        args.append(before_attempt)
    n = int(conn.execute(sql, args).fetchone()[0])
    n += count_judge_problems(conn, card_id=card_id, code=pc.JUDGE_AGY_429_QUOTA_LEFT)
    return n


#: P1a-DEFAULT (DN-03): at most this many (rule, path) pairs of one snapshot are stored
#: (the first ones in sort order; ``violations_total`` keeps the count) ...
SCOPE_FACTS_MAX = 200
#: ... and at most this many are remembered as seen in one attempt: past that no pair is
#: new any more, so a worker making 200k stray files costs a bounded row and few events.
SCOPE_SEEN_MAX = 2000


@dataclass(frozen=True, kw_only=True)
class ScopeFacts:
    """Scope-rule facts of an attempt's latest snapshot (DN-03, attempts.scope_facts)."""

    tree: str  # the snapshot tree the rules ran on
    #: (rule, path) true at that snapshot, sorted; at most SCOPE_FACTS_MAX of them.
    violations: tuple[tuple[str, str], ...]
    seen: tuple[tuple[str, str], ...]  # (rule, path) seen in this attempt, sorted, capped
    at: float
    violations_total: int = 0  # how many pairs that snapshot had in all


def _pairs(items: Iterable[Sequence[str]]) -> tuple[tuple[str, str], ...]:
    return tuple(sorted({(str(a), str(b)) for a, b in items}))


def get_scope_facts(conn: Connection, attempt_id: str) -> ScopeFacts | None:
    row = conn.execute("SELECT scope_facts FROM attempts WHERE id = ?", (attempt_id,)).fetchone()
    d = _json_or_none(row["scope_facts"]) if row is not None else None
    if not isinstance(d, dict) or not isinstance(d.get("tree"), str):
        return None
    violations = _pairs(d.get("violations") or ())
    return ScopeFacts(
        tree=d["tree"],
        violations=violations,
        seen=_pairs(d.get("seen") or ()),
        at=float(d.get("at") or 0.0),
        violations_total=int(d.get("violations_total") or len(violations)),
    )


def update_scope_facts(
    conn: Connection,
    attempt_id: str,
    *,
    tree: str,
    violations: Iterable[Sequence[str]],
    total: int | None = None,
    now: float | None = None,
) -> tuple[tuple[str, str], ...]:
    """Store the (rule, path) violations of a new snapshot; returns the pairs never seen
    before in this attempt (one HIGH ``scope_violation`` event each, DN-03). Bounded:
    SCOPE_FACTS_MAX pairs stored (``total``: how many the snapshot had, when the caller
    cut them), SCOPE_SEEN_MAX remembered."""
    t = _now(now)
    with conn:
        prev = get_scope_facts(conn, attempt_id)
        everything = _pairs(violations)
        current = everything[:SCOPE_FACTS_MAX]
        seen_before = set(prev.seen) if prev is not None else set()
        room = max(0, SCOPE_SEEN_MAX - len(seen_before))
        new = tuple(p for p in current if p not in seen_before)[:room]
        seen = _pairs([*seen_before, *new])
        value = {
            "tree": tree,
            "violations": [list(p) for p in current],
            "violations_total": max(total or 0, len(everything)),
            "seen": [list(p) for p in seen],
            "at": t,
        }
        _set_attempt_column(conn, attempt_id, "scope_facts", dumps(value))
    return new


@dataclass(frozen=True, kw_only=True)
class AttemptEndMark:
    """What an attempt's classification decided, written before the card moves on (DN-15
    part 2, attempts.end_mark). After a crash an attempt with a complete mark and a tree
    goes to the done path instead of running again; an incomplete mark is ignored."""

    outcome: Outcome
    reason: str | None
    counts_as_failure: bool
    worker_status: str | None  # handoff.STATUS_DONE | STATUS_BLOCKED | None (no valid status)
    blocked_reason: str | None
    leaked: bool  # §6.4: the result is excluded
    result_tree: str | None
    changed: bool  # the result tree differs from the start (or resume seed) tree
    claims: dict[str, Any] | None  # the worker's own words (UNVERIFIED); None when leaked
    at: float


def set_attempt_end_mark(conn: Connection, attempt_id: str, mark: AttemptEndMark) -> None:
    d = asdict(mark)
    d["outcome"] = Outcome(mark.outcome).value
    _set_attempt_column(conn, attempt_id, "end_mark", dumps(d))


def get_attempt_end_mark(conn: Connection, attempt_id: str) -> AttemptEndMark | None:
    """The stored mark, or None when there is none or it is incomplete or malformed."""
    row = conn.execute("SELECT end_mark FROM attempts WHERE id = ?", (attempt_id,)).fetchone()
    d = _json_or_none(row["end_mark"]) if row is not None else None
    if not isinstance(d, dict):
        return None
    try:
        claims = d["claims"]
        return AttemptEndMark(
            outcome=Outcome(d["outcome"]),
            reason=d["reason"],
            counts_as_failure=bool(d["counts_as_failure"]),
            worker_status=d["worker_status"],
            blocked_reason=d["blocked_reason"],
            leaked=bool(d["leaked"]),
            result_tree=d["result_tree"],
            changed=bool(d["changed"]),
            claims=claims if isinstance(claims, dict) else None,
            at=float(d["at"]),
        )
    except (KeyError, TypeError, ValueError):
        return None


# ---------------------------------------------------------------------------
# Verdicts (§8.5)


@dataclass(frozen=True, kw_only=True)
class VerdictRecord:
    id: str  # "V1"
    verdict: Verdict
    cost_usd: float | None
    created_at: float
    #: ``gitops.content_id`` of the judged diff; None on rows made before DB schema 2.
    content_id: str | None = None


def _verdict(row: Any) -> VerdictRecord:
    return VerdictRecord(
        id=row["id"],
        verdict=Verdict(
            card_id=row["card_id"],
            attempt_id=row["attempt_id"],
            head_sha=row["head_sha"],
            patch_id=row["patch_id"],
            diff_sha256=row["diff_sha256"],
            verifier_offering=row["verifier_offering"],
            served_model=row["served_model"],
            diversity=Diversity(row["diversity"]),
            rubric_version=row["rubric_version"],
            verdict=VerdictValue(row["verdict"]),
            findings=tuple(Finding(**f) for f in json.loads(row["findings"])),
            repro_tests=tuple(json.loads(row["repro_tests"])),
        ),
        cost_usd=row["cost_usd"],
        created_at=row["created_at"],
        # A read-only reader may meet a DB the manager has not migrated yet (schema 1).
        content_id=row["content_id"] if "content_id" in row.keys() else None,
    )


def insert_verdict(
    conn: Connection,
    v: Verdict,
    *,
    cost_usd: float | None = None,
    now: float | None = None,
    content_id: str | None = None,
) -> str:
    """Store a §8.5 record. ``content_id``: ``gitops.content_id`` of the judged diff,
    the identity later verdicts and candidates are matched on (None: ``patch_id`` only)."""
    with conn:
        vid = next_id(conn, ids.Kind.VERDICT)
        conn.execute(
            "INSERT INTO verdicts(id, card_id, attempt_id, head_sha, patch_id, diff_sha256, "
            "verifier_offering, served_model, diversity, rubric_version, verdict, findings, repro_tests, "
            "cost_usd, created_at, content_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                vid,
                v.card_id,
                v.attempt_id,
                v.head_sha,
                v.patch_id,
                v.diff_sha256,
                v.verifier_offering,
                v.served_model,
                Diversity(v.diversity).value,
                v.rubric_version,
                VerdictValue(v.verdict).value,
                dumps([asdict(f) for f in v.findings]),
                dumps(list(v.repro_tests)),
                cost_usd,
                _now(now),
                content_id or None,
            ),
        )
    return vid


def get_verdict(conn: Connection, verdict_id: str) -> VerdictRecord | None:
    row = conn.execute("SELECT * FROM verdicts WHERE id = ?", (verdict_id,)).fetchone()
    return _verdict(row) if row else None


#: Same change (§8.5, §9.1 item 3). P1a-DEFAULT (review round 4): a row with a content id
#: matches on it alone (whitespace-exact, independent of the git version and of the base);
#: a row from before DB schema 2, or a caller without a content id, matches on patch_id.
_SAME_CHANGE = "(content_id = ? OR ((content_id IS NULL OR ? IS NULL) AND patch_id = ?))"


def _same_change_args(patch_id: str, content_id: str | None) -> tuple[str | None, str | None, str]:
    cid = content_id or None
    return cid, cid, patch_id


def verdicts_by_patch_id(
    conn: Connection, card_id: str, patch_id: str, *, content_id: str | None = None
) -> list[VerdictRecord]:
    rows = conn.execute(
        f"SELECT * FROM verdicts WHERE card_id = ? AND {_SAME_CHANGE} ORDER BY rowid",
        (card_id, *_same_change_args(patch_id, content_id)),
    )
    return [_verdict(r) for r in rows]


def lineage_fails_by_patch_id(
    conn: Connection, card_id: str, patch_id: str, *, content_id: str | None = None
) -> list[VerdictRecord]:
    """FAIL verdicts on this change for the card or any card of its lineage (§8.5, §3.1).

    A FAIL is pinned to the change, and a lineage keeps its failure history when the
    work is re-planned, so a new card of the same lineage cannot merge a FAILed patch.
    Pass the change's ``content_id`` when known (see ``_SAME_CHANGE``).
    """
    rows = conn.execute(
        f"SELECT * FROM verdicts WHERE {_SAME_CHANGE} AND verdict = ? AND (card_id = ? OR card_id IN "
        "(SELECT id FROM cards WHERE lineage_id = (SELECT lineage_id FROM cards WHERE id = ?))) "
        "ORDER BY rowid",
        (*_same_change_args(patch_id, content_id), VerdictValue.FAIL.value, card_id, card_id),
    )
    return [_verdict(r) for r in rows]


def find_pass_by_patch_id(
    conn: Connection,
    card_id: str,
    patch_id: str,
    *,
    merge_eligible: bool = True,
    content_id: str | None = None,
) -> VerdictRecord | None:
    """Latest PASS for this build change (§9.1 patch-id reuse), or None.

    P1a-DEFAULT: a FAIL on the same change wins, also one given to another card of
    the same lineage: it is pinned to that change and cannot be overturned by
    asking another verifier or re-planning (§8.5, §3.1). With ``merge_eligible``
    a same-model-fresh PASS does not count, since it does not meet decision 3
    (§8.4). Pass the change's ``content_id`` when known (see ``_SAME_CHANGE``).
    """
    if lineage_fails_by_patch_id(conn, card_id, patch_id, content_id=content_id):
        return None
    records = verdicts_by_patch_id(conn, card_id, patch_id, content_id=content_id)
    for r in reversed(records):
        if r.verdict.verdict is not VerdictValue.PASS:
            continue
        if merge_eligible and r.verdict.diversity is Diversity.SAME_MODEL_FRESH:
            continue
        return r
    return None


def latest_verdict_for_card(conn: Connection, card_id: str) -> VerdictRecord | None:
    row = conn.execute(
        "SELECT * FROM verdicts WHERE card_id = ? ORDER BY rowid DESC LIMIT 1", (card_id,)
    ).fetchone()
    return _verdict(row) if row else None


# ---------------------------------------------------------------------------
# Merge queue (§9.1, §2.1 two-phase record)


@dataclass(frozen=True, kw_only=True)
class MergeRecord:
    id: str  # "M1"
    repo_id: str
    card_id: str
    status: MergeStatus
    candidate_sha: str | None
    expected_old_sha: str | None
    patch_id: str | None
    reason: str | None
    enqueued_at: float
    updated_at: float
    merged_at: float | None


def _merge(row: Any) -> MergeRecord:
    return MergeRecord(
        id=row["id"],
        repo_id=row["repo_id"],
        card_id=row["card_id"],
        status=MergeStatus(row["status"]),
        candidate_sha=row["candidate_sha"],
        expected_old_sha=row["expected_old_sha"],
        patch_id=row["patch_id"],
        reason=row["reason"],
        enqueued_at=row["enqueued_at"],
        updated_at=row["updated_at"],
        merged_at=row["merged_at"],
    )


def enqueue_merge(
    conn: Connection,
    repo_id: str,
    card_id: str,
    *,
    patch_id: str | None = None,
    now: float | None = None,
) -> str:
    t = _now(now)
    with conn:
        mid = next_id(conn, ids.Kind.MERGE)
        conn.execute(
            "INSERT INTO merges(id, repo_id, card_id, status, patch_id, enqueued_at, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?)",
            (mid, repo_id, card_id, MergeStatus.QUEUED.value, patch_id, t, t),
        )
    return mid


def get_merge(conn: Connection, merge_id: str) -> MergeRecord | None:
    row = conn.execute("SELECT * FROM merges WHERE id = ?", (merge_id,)).fetchone()
    return _merge(row) if row else None


def card_merged_at(conn: Connection, card_id: str) -> float | None:
    """When the card's change reached main (its first MERGED merge), or None (DN-18)."""
    row = conn.execute(
        "SELECT MIN(merged_at) AS t FROM merges WHERE card_id = ? AND status = ?",
        (card_id, MergeStatus.MERGED.value),
    ).fetchone()
    return row["t"] if row is not None else None


def set_merge_status(
    conn: Connection,
    merge_id: str,
    status: MergeStatus,
    *,
    candidate_sha: str | None = None,
    expected_old_sha: str | None = None,
    reason: str | None = None,
    now: float | None = None,
) -> MergeRecord:
    """Move a merge row. ``None`` keeps a stored SHA.

    COMMITTING needs both SHAs: it is the record written and committed before
    the compare-and-swap ``update-ref`` (§2.1), and recovery compares the real
    ``main`` with ``candidate_sha``.
    """
    status = MergeStatus(status)
    t = _now(now)
    with conn:
        cur = get_merge(conn, merge_id)
        if cur is None:
            raise KeyError(f"merge {merge_id} not found")
        cand = candidate_sha if candidate_sha is not None else cur.candidate_sha
        old = expected_old_sha if expected_old_sha is not None else cur.expected_old_sha
        if status is MergeStatus.COMMITTING and (not cand or not old):
            raise ValueError("committing needs candidate_sha and expected_old_sha (§2.1)")
        conn.execute(
            "UPDATE merges SET status = ?, candidate_sha = ?, expected_old_sha = ?, "
            "reason = COALESCE(?, reason), updated_at = ?, merged_at = ? WHERE id = ?",
            (
                status.value,
                cand,
                old,
                reason,
                t,
                t if status is MergeStatus.MERGED else cur.merged_at,
                merge_id,
            ),
        )
        out = get_merge(conn, merge_id)
    assert out is not None
    return out


def get_committing(conn: Connection, repo_id: str | None = None) -> list[MergeRecord]:
    """Rows left in COMMITTING: what crash recovery must settle (§2.1)."""
    sql, args = "SELECT * FROM merges WHERE status = ?", [MergeStatus.COMMITTING.value]
    if repo_id is not None:
        sql += " AND repo_id = ?"
        args.append(repo_id)
    return [_merge(r) for r in conn.execute(sql + " ORDER BY rowid", args)]


def list_queued_merges(conn: Connection, repo_id: str) -> list[MergeRecord]:
    """The repo's queue in arrival order (§9.1 one queue per repo)."""
    rows = conn.execute(
        "SELECT * FROM merges WHERE repo_id = ? AND status = ? ORDER BY enqueued_at, rowid",
        (repo_id, MergeStatus.QUEUED.value),
    )
    return [_merge(r) for r in rows]


# ---------------------------------------------------------------------------
# Offerings and limits (§4.2-4.4, §17.6)


@dataclass(frozen=True, kw_only=True)
class OfferingState:
    offering: Offering
    disabled: bool
    disabled_reason: str | None
    in_config: bool  # False once routes.toml no longer lists it


def _offering(row: Any) -> OfferingState:
    return OfferingState(
        offering=Offering(
            id=row["id"],
            harness=row["harness"],
            route=row["route"],
            model_alias=row["model_alias"],
            model=row["model"],
            effort=row["effort"],
            model_vendor=row["model_vendor"],
            limit_owner=row["limit_owner"],
        ),
        disabled=bool(row["disabled"]),
        disabled_reason=row["disabled_reason"],
        in_config=bool(row["in_config"]),
    )


def upsert_offerings(conn: Connection, offerings: Iterable[Offering], *, now: float | None = None) -> None:
    """Store the offerings of an applied config. Disabled flags survive; offerings
    missing from the new config are kept with ``in_config = 0``."""
    t = _now(now)
    seen: list[str] = []
    with conn:
        for o in offerings:
            seen.append(o.id)
            conn.execute(
                "INSERT INTO offerings(id, harness, route, model_alias, model, effort, model_vendor, "
                "limit_owner, in_config, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?) "
                "ON CONFLICT(id) DO UPDATE SET harness = excluded.harness, route = excluded.route, "
                "model_alias = excluded.model_alias, model = excluded.model, effort = excluded.effort, "
                "model_vendor = excluded.model_vendor, limit_owner = excluded.limit_owner, "
                "in_config = 1, updated_at = excluded.updated_at",
                (
                    o.id,
                    o.harness,
                    o.route,
                    o.model_alias,
                    o.model,
                    o.effort,
                    o.model_vendor,
                    o.limit_owner,
                    t,
                ),
            )
        ph, vals = _in(seen)
        conn.execute(
            f"UPDATE offerings SET in_config = 0, updated_at = ? WHERE id NOT IN {ph} AND in_config = 1",
            [t, *vals],
        )


def get_offering(conn: Connection, offering_id: str) -> OfferingState | None:
    row = conn.execute("SELECT * FROM offerings WHERE id = ?", (offering_id,)).fetchone()
    return _offering(row) if row else None


def list_offerings(conn: Connection, *, include_removed: bool = False) -> list[OfferingState]:
    sql = "SELECT * FROM offerings" + ("" if include_removed else " WHERE in_config = 1")
    return [_offering(r) for r in conn.execute(sql + " ORDER BY rowid")]


def disable_offering(conn: Connection, offering_id: str, reason: str, *, now: float | None = None) -> None:
    with conn:
        cur = conn.execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?, updated_at = ? WHERE id = ?",
            (reason, _now(now), offering_id),
        )
        _require_row(cur.rowcount, "offering", offering_id)


def enable_offering(conn: Connection, offering_id: str, *, now: float | None = None) -> None:
    with conn:
        cur = conn.execute(
            "UPDATE offerings SET disabled = 0, disabled_reason = NULL, updated_at = ? WHERE id = ?",
            (_now(now), offering_id),
        )
        _require_row(cur.rowcount, "offering", offering_id)


def set_exhausted(
    conn: Connection,
    limit_owner: str,
    window: str,
    until: float | None,
    *,
    now: float | None = None,
) -> None:
    """Record that a limit bundle (account + window, §17.6) is spent until ``until``.
    ``None`` clears it."""
    with conn:
        conn.execute(
            "INSERT INTO limit_state(limit_owner, window_name, exhausted_until, updated_at) "
            "VALUES (?, ?, ?, ?) ON CONFLICT(limit_owner, window_name) DO UPDATE SET "
            "exhausted_until = excluded.exhausted_until, updated_at = excluded.updated_at",
            (limit_owner, window, until, _now(now)),
        )


def exhausted_until(conn: Connection, limit_owner: str, *, now: float | None = None) -> float | None:
    """Latest ``exhausted_until`` over the owner's windows. With ``now``, a time
    already past counts as not exhausted and gives None (§4.3 step 1)."""
    row = conn.execute(
        "SELECT MAX(exhausted_until) FROM limit_state WHERE limit_owner = ?", (limit_owner,)
    ).fetchone()
    until = row[0]
    if until is None or (now is not None and until <= now):
        return None
    return float(until)


# ---------------------------------------------------------------------------
# Stops (§11.2) and manager flags


class StopScope(StrEnum):
    ALL = "all"
    CARD = "card"
    OFFERING = "offering"
    VENDOR = "vendor"


@dataclass(frozen=True, kw_only=True)
class Stop:
    id: int
    scope: StopScope
    target: str | None
    created_at: float
    cleared_at: float | None


def _stop(row: Any) -> Stop:
    return Stop(
        id=row["id"],
        scope=StopScope(row["scope"]),
        target=row["target"],
        created_at=row["created_at"],
        cleared_at=row["cleared_at"],
    )


def _stop_args(scope: StopScope, target: str | None) -> tuple[StopScope, str | None]:
    scope = StopScope(scope)
    if (scope is StopScope.ALL) != (target is None):
        raise ValueError("a full stop has no target; a partial stop needs one")
    return scope, target


def add_stop(
    conn: Connection, scope: StopScope, target: str | None = None, *, now: float | None = None
) -> int:
    """Record a stop. An identical active stop is reused (returns its id)."""
    scope, target = _stop_args(scope, target)
    with conn:
        row = conn.execute(
            "SELECT id FROM stops WHERE scope = ? AND target IS ? AND cleared_at IS NULL",
            (scope.value, target),
        ).fetchone()
        if row:
            return int(row[0])
        cur = conn.execute(
            "INSERT INTO stops(scope, target, created_at) VALUES (?, ?, ?)", (scope.value, target, _now(now))
        )
    return int(cur.lastrowid or 0)


def clear_stop(
    conn: Connection, scope: StopScope, target: str | None = None, *, now: float | None = None
) -> int:
    """Clear active stops of this scope and target; returns how many."""
    scope, target = _stop_args(scope, target)
    with conn:
        cur = conn.execute(
            "UPDATE stops SET cleared_at = ? WHERE scope = ? AND target IS ? AND cleared_at IS NULL",
            (_now(now), scope.value, target),
        )
    return cur.rowcount


def active_stops(conn: Connection) -> list[Stop]:
    return [_stop(r) for r in conn.execute("SELECT * FROM stops WHERE cleared_at IS NULL ORDER BY id")]


def kv_get(conn: Connection, key: str, default: Any = None) -> Any:
    row = conn.execute("SELECT value FROM kv WHERE key = ?", (key,)).fetchone()
    return default if row is None else json.loads(row[0])


def kv_set(conn: Connection, key: str, value: Any, *, now: float | None = None) -> None:
    with conn:
        conn.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET "
            "value = excluded.value, updated_at = excluded.updated_at",
            (key, dumps(value), _now(now)),
        )


# ---------------------------------------------------------------------------
# Ledger (§12): one row per CLI call


def ledger_append(
    conn: Connection,
    *,
    offering_id: str,
    attempt_id: str | None = None,
    served_model: str | None = None,
    tokens_in: int = 0,
    tokens_out: int = 0,
    cache_read_tokens: int = 0,
    cache_write_tokens: int = 0,
    usd_est: float | None = None,
    duration_s: float | None = None,
    ts: float | None = None,
) -> int:
    with conn:
        cur = conn.execute(
            "INSERT INTO ledger(ts, attempt_id, offering_id, served_model, tokens_in, tokens_out, "
            "cache_read_tokens, cache_write_tokens, usd_est, duration_s) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                _now(ts),
                attempt_id,
                offering_id,
                served_model,
                tokens_in,
                tokens_out,
                cache_read_tokens,
                cache_write_tokens,
                usd_est,
                duration_s,
            ),
        )
    return int(cur.lastrowid or 0)


def ledger_for_attempt(conn: Connection, attempt_id: str) -> list[dict[str, Any]]:
    rows = conn.execute("SELECT * FROM ledger WHERE attempt_id = ? ORDER BY id", (attempt_id,))
    return [dict(r) for r in rows]


# ---------------------------------------------------------------------------
# Control snapshots (§19.3 `orch policy apply`)


@dataclass(frozen=True, kw_only=True)
class PolicySnapshot:
    id: int
    hash: str
    files: dict[str, str]  # bundle name ("routes.toml", "rubrics/default.md") -> text
    applied_at: float


def insert_policy_snapshot(
    conn: Connection, hash: str, files: Mapping[str, str], *, now: float | None = None
) -> int:
    with conn:
        cur = conn.execute(
            "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, ?)",
            (hash, dumps(dict(files)), _now(now)),
        )
    return int(cur.lastrowid or 0)


def latest_policy_snapshot(conn: Connection) -> PolicySnapshot | None:
    row = conn.execute("SELECT * FROM policy_snapshots ORDER BY id DESC LIMIT 1").fetchone()
    if row is None:
        return None
    return PolicySnapshot(
        id=row["id"], hash=row["hash"], files=json.loads(row["files"]), applied_at=row["applied_at"]
    )


# ---------------------------------------------------------------------------
# Hosts (§17.1, §17.2)


@dataclass(frozen=True, kw_only=True)
class HostRow:
    id: str
    kind: str
    enabled: bool
    config: dict[str, Any]
    in_config: bool


def upsert_hosts(
    conn: Connection, hosts: Mapping[str, Mapping[str, Any]], *, now: float | None = None
) -> None:
    """Store hosts.toml entries (each mapping has at least ``kind`` and ``enabled``).
    Hosts missing from the new config stay with ``in_config = 0``."""
    t = _now(now)
    with conn:
        for host_id, cfg in hosts.items():
            conn.execute(
                "INSERT INTO hosts(id, kind, enabled, config, in_config, updated_at) "
                "VALUES (?, ?, ?, ?, 1, ?) ON CONFLICT(id) DO UPDATE SET kind = excluded.kind, "
                "enabled = excluded.enabled, config = excluded.config, in_config = 1, "
                "updated_at = excluded.updated_at",
                (host_id, str(cfg["kind"]), int(bool(cfg["enabled"])), dumps(dict(cfg)), t),
            )
        ph, vals = _in(hosts.keys())
        conn.execute(
            f"UPDATE hosts SET in_config = 0, updated_at = ? WHERE id NOT IN {ph} AND in_config = 1",
            [t, *vals],
        )


def list_hosts(conn: Connection, *, include_removed: bool = False) -> list[HostRow]:
    sql = "SELECT * FROM hosts" + ("" if include_removed else " WHERE in_config = 1")
    return [
        HostRow(
            id=r["id"],
            kind=r["kind"],
            enabled=bool(r["enabled"]),
            config=json.loads(r["config"]),
            in_config=bool(r["in_config"]),
        )
        for r in conn.execute(sql + " ORDER BY rowid")
    ]


def append_host_sample(
    conn: Connection, host_id: str, data: Mapping[str, Any], *, ts: float | None = None
) -> int:
    with conn:
        cur = conn.execute(
            "INSERT INTO host_samples(host_id, ts, data) VALUES (?, ?, ?)",
            (host_id, _now(ts), dumps(dict(data))),
        )
    return int(cur.lastrowid or 0)


def latest_host_sample(conn: Connection, host_id: str) -> tuple[float, dict[str, Any]] | None:
    row = conn.execute(
        "SELECT ts, data FROM host_samples WHERE host_id = ? ORDER BY ts DESC, id DESC LIMIT 1", (host_id,)
    ).fetchone()
    return None if row is None else (row["ts"], json.loads(row["data"]))


# ---------------------------------------------------------------------------
# Retry and judge-exclusion state across a restart (schema 3, card_retry; DN-07)


@dataclass(frozen=True, kw_only=True)
class CardRetry:
    """The persisted part of a card's uncounted-retry memory. Times are epoch seconds
    (the manager clock), so they mean the same after a restart."""

    card_id: str
    #: Vendors that refused the card's content (§5 policy_block): never sent again.
    blocked_vendors: frozenset[str] = frozenset()
    #: Offerings that just failed with an infra outcome: skipped while another is left.
    avoid: frozenset[str] = frozenset()
    not_before: float = 0.0  # the card does not start before this (§5 backoff)
    judge_excluded: dict[str, float] = field(default_factory=dict)  # offering id -> until
    updated_at: float = 0.0

    def live(self, now: float) -> CardRetry:
        """A copy without what expired by ``now`` (recovery trims with the current time)."""
        return replace(
            self,
            not_before=self.not_before if self.not_before > now else 0.0,
            judge_excluded={o: t for o, t in self.judge_excluded.items() if t > now},
        )

    @property
    def empty(self) -> bool:
        return not (self.blocked_vendors or self.avoid or self.not_before or self.judge_excluded)


def _card_retry(row: Any) -> CardRetry:
    return CardRetry(
        card_id=row["card_id"],
        blocked_vendors=frozenset(json.loads(row["blocked_vendors"])),
        avoid=frozenset(json.loads(row["avoid"])),
        not_before=float(row["not_before"]),
        judge_excluded={str(k): float(v) for k, v in json.loads(row["judge_excluded"]).items()},
        updated_at=row["updated_at"],
    )


def save_card_retry(
    conn: Connection,
    card_id: str,
    *,
    blocked_vendors: Iterable[str] = (),
    avoid: Iterable[str] = (),
    not_before: float = 0.0,
    judge_excluded: Mapping[str, float] | None = None,
    now: float | None = None,
) -> None:
    """Replace the card's stored retry state. All empty: the row goes."""
    rec = CardRetry(
        card_id=card_id,
        blocked_vendors=frozenset(blocked_vendors),
        avoid=frozenset(avoid),
        not_before=float(not_before or 0.0),
        judge_excluded={str(k): float(v) for k, v in (judge_excluded or {}).items()},
    )
    with conn:
        if rec.empty:
            conn.execute("DELETE FROM card_retry WHERE card_id = ?", (card_id,))
            return
        conn.execute(
            "INSERT INTO card_retry(card_id, blocked_vendors, avoid, not_before, judge_excluded, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(card_id) DO UPDATE SET "
            "blocked_vendors = excluded.blocked_vendors, avoid = excluded.avoid, "
            "not_before = excluded.not_before, judge_excluded = excluded.judge_excluded, "
            "updated_at = excluded.updated_at",
            (
                card_id,
                dumps(sorted(rec.blocked_vendors)),
                dumps(sorted(rec.avoid)),
                rec.not_before,
                dumps(rec.judge_excluded),
                _now(now),
            ),
        )


def get_card_retry(conn: Connection, card_id: str) -> CardRetry | None:
    row = conn.execute("SELECT * FROM card_retry WHERE card_id = ?", (card_id,)).fetchone()
    return _card_retry(row) if row else None


def list_card_retries(conn: Connection) -> list[CardRetry]:
    return [_card_retry(r) for r in conn.execute("SELECT * FROM card_retry ORDER BY rowid")]


def clear_card_retry(conn: Connection, card_id: str) -> bool:
    """Forget the card's retry state (the card changed, merged, or a person unheld it)."""
    with conn:
        cur = conn.execute("DELETE FROM card_retry WHERE card_id = ?", (card_id,))
    return cur.rowcount == 1


# ---------------------------------------------------------------------------
# Judge problem codes per run and offering (schema 3, judge_problems; §8.6)


@dataclass(frozen=True, kw_only=True)
class JudgeProblem:
    id: int
    card_id: str
    attempt_id: str  # the build attempt judged
    candidate_sha: str | None  # merge candidate head when re-judged at merge (CandidateKey[1])
    offering_id: str  # the verify offering
    verdict_id: str | None  # None: the run left no verdict row
    code: str  # orch.problem_codes JUDGE group
    detail: str | None
    created_at: float


def _judge_problem(row: Any) -> JudgeProblem:
    return JudgeProblem(
        id=row["id"],
        card_id=row["card_id"],
        attempt_id=row["attempt_id"],
        candidate_sha=row["candidate_sha"],
        offering_id=row["offering_id"],
        verdict_id=row["verdict_id"],
        code=row["code"],
        detail=row["detail"],
        created_at=row["created_at"],
    )


def record_judge_problem(
    conn: Connection,
    *,
    card_id: str,
    attempt_id: str,
    offering_id: str,
    code: str,
    verdict_id: str | None = None,
    candidate_sha: str | None = None,
    detail: str | None = None,
    now: float | None = None,
) -> int:
    """Record one problem code of a judge run (§8.6: per verdict and offering). A rule is
    recorded first and enforced later (DN-08, DN-26). ``code`` must be a known code.
    P1a-DEFAULT: ``detail`` is cut at 500 characters."""
    if code not in pc.ALL:
        raise ValueError(f"unknown problem code {code!r}")
    with conn:
        cur = conn.execute(
            "INSERT INTO judge_problems(card_id, attempt_id, candidate_sha, offering_id, verdict_id, code, "
            "detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                card_id,
                attempt_id,
                candidate_sha,
                offering_id,
                verdict_id,
                code,
                None if detail is None else detail[:500],
                _now(now),
            ),
        )
    return int(cur.lastrowid or 0)


_ANY: Any = object()


def _judge_problem_where(
    card_id: str | None,
    attempt_id: str | None,
    offering_id: str | None,
    code: str | None,
    verdict_id: str | None,
    candidate_sha: Any,
) -> tuple[str, list[Any]]:
    where, args = ["1=1"], []
    for col, val in (
        ("card_id", card_id),
        ("attempt_id", attempt_id),
        ("offering_id", offering_id),
        ("code", code),
        ("verdict_id", verdict_id),
    ):
        if val is not None:
            where.append(f"{col} = ?")
            args.append(val)
    if candidate_sha is not _ANY:
        where.append("candidate_sha IS ?")
        args.append(candidate_sha)
    return " AND ".join(where), args


def list_judge_problems(
    conn: Connection,
    *,
    card_id: str | None = None,
    attempt_id: str | None = None,
    offering_id: str | None = None,
    code: str | None = None,
    verdict_id: str | None = None,
    candidate_sha: Any = _ANY,
) -> list[JudgeProblem]:
    """Rows matching every filter given. ``candidate_sha``: leave out for any; pass None
    for runs before merge (no candidate) or a SHA for one merge candidate."""
    cond, args = _judge_problem_where(card_id, attempt_id, offering_id, code, verdict_id, candidate_sha)
    rows = conn.execute(f"SELECT * FROM judge_problems WHERE {cond} ORDER BY id", args)
    return [_judge_problem(r) for r in rows]


def count_judge_problems(
    conn: Connection,
    *,
    card_id: str | None = None,
    attempt_id: str | None = None,
    offering_id: str | None = None,
    code: str | None = None,
    verdict_id: str | None = None,
    candidate_sha: Any = _ANY,
) -> int:
    """How many rows match (same filters as ``list_judge_problems``)."""
    cond, args = _judge_problem_where(card_id, attempt_id, offering_id, code, verdict_id, candidate_sha)
    return int(conn.execute(f"SELECT COUNT(*) FROM judge_problems WHERE {cond}", args).fetchone()[0])


# ---------------------------------------------------------------------------
# R2 check results by tree and check config (schema 3, check_results; DN-13, DN-18)


def check_config_key(parts: Mapping[str, Any]) -> str:
    """Key of everything a check result depends on besides the trees (pin hashes, criteria,
    acceptance paths, image id, R2 limits, ...): equal inputs give equal keys."""
    return "ck1:" + hashlib.sha256(dumps(dict(parts)).encode("utf-8")).hexdigest()


@dataclass(frozen=True, kw_only=True)
class CheckResultRecord:
    id: int
    repo_id: str
    purpose: CheckPurpose
    from_tree: str  # "" when the check has no base tree (a baseline)
    tree: str
    config_key: str  # check_config_key(...)
    outcome: CheckOutcome
    report: dict[str, Any]  # the writer's summary (JSON object)
    card_id: str | None
    attempt_id: str | None
    checked_at: float  # last time this result was stored or confirmed


def _check_result(row: Any) -> CheckResultRecord:
    report = _json_or_none(row["report"])
    return CheckResultRecord(
        id=row["id"],
        repo_id=row["repo_id"],
        purpose=CheckPurpose(row["purpose"]),
        from_tree=row["from_tree"],
        tree=row["tree"],
        config_key=row["config_key"],
        outcome=CheckOutcome(row["outcome"]),
        report=report if isinstance(report, dict) else {},
        card_id=row["card_id"],
        attempt_id=row["attempt_id"],
        checked_at=row["checked_at"],
    )


def put_check_result(
    conn: Connection,
    *,
    repo_id: str,
    purpose: CheckPurpose,
    tree: str,
    config_key: str,
    outcome: CheckOutcome,
    report: Mapping[str, Any] | None = None,
    from_tree: str = "",
    card_id: str | None = None,
    attempt_id: str | None = None,
    now: float | None = None,
) -> int:
    """Store a clean result (never an R2 infra error or timeout); the same key is replaced."""
    with conn:
        conn.execute(
            "INSERT INTO check_results(repo_id, purpose, from_tree, tree, config_key, outcome, report, "
            "card_id, attempt_id, checked_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) "
            "ON CONFLICT(repo_id, purpose, from_tree, tree, config_key) DO UPDATE SET "
            "outcome = excluded.outcome, report = excluded.report, card_id = excluded.card_id, "
            "attempt_id = excluded.attempt_id, checked_at = excluded.checked_at",
            (
                repo_id,
                CheckPurpose(purpose).value,
                from_tree or "",
                tree,
                config_key,
                CheckOutcome(outcome).value,
                dumps(dict(report or {})),
                card_id,
                attempt_id,
                _now(now),
            ),
        )
        row = conn.execute(
            "SELECT id FROM check_results WHERE repo_id = ? AND purpose = ? AND from_tree = ? AND tree = ? "
            "AND config_key = ?",
            (repo_id, CheckPurpose(purpose).value, from_tree or "", tree, config_key),
        ).fetchone()
    return int(row[0])


def get_check_result(
    conn: Connection,
    *,
    repo_id: str,
    purpose: CheckPurpose,
    tree: str,
    config_key: str,
    from_tree: str = "",
) -> CheckResultRecord | None:
    row = conn.execute(
        "SELECT * FROM check_results WHERE repo_id = ? AND purpose = ? AND from_tree = ? AND tree = ? "
        "AND config_key = ?",
        (repo_id, CheckPurpose(purpose).value, from_tree or "", tree, config_key),
    ).fetchone()
    return _check_result(row) if row else None


def latest_check_result(
    conn: Connection,
    repo_id: str,
    purpose: CheckPurpose,
    *,
    tree: str | None = None,
    config_key: str | None = None,
    card_id: str | None = None,
    attempt_id: str | None = None,
) -> CheckResultRecord | None:
    """Newest result of the repo for this purpose (e.g. the main baseline at start-up, or a
    build card's preview at its test card's attempt, DN-18)."""
    sql = "SELECT * FROM check_results WHERE repo_id = ? AND purpose = ?"
    args: list[Any] = [repo_id, CheckPurpose(purpose).value]
    for column, value in (
        ("tree", tree),
        ("config_key", config_key),
        ("card_id", card_id),
        ("attempt_id", attempt_id),
    ):
        if value is not None:
            sql += f" AND {column} = ?"
            args.append(value)
    row = conn.execute(sql + " ORDER BY checked_at DESC, id DESC LIMIT 1", args).fetchone()
    return _check_result(row) if row else None


def drop_check_results(
    conn: Connection, *, purpose: CheckPurpose, outcomes: Iterable[CheckOutcome], repo_id: str | None = None
) -> int:
    """Drop stored results of ``purpose`` with one of ``outcomes`` (DN-13: a policy apply
    measures main's blocking baselines again); returns how many."""
    vals = [CheckOutcome(o).value for o in outcomes]
    if not vals:
        return 0
    sql = f"DELETE FROM check_results WHERE purpose = ? AND outcome IN ({','.join('?' * len(vals))})"
    args: list[Any] = [CheckPurpose(purpose).value, *vals]
    if repo_id is not None:
        sql += " AND repo_id = ?"
        args.append(repo_id)
    with conn:
        cur = conn.execute(sql, args)
    return cur.rowcount


def prune_check_results(conn: Connection, *, older_than: float) -> int:
    """Drop results last stored or confirmed before ``older_than``; returns how many."""
    with conn:
        cur = conn.execute("DELETE FROM check_results WHERE checked_at < ?", (older_than,))
    return cur.rowcount


# ---------------------------------------------------------------------------
# R2 places: readiness check and per-place breaker (schema 3, r2_places; DN-19, DN-21)


@dataclass(frozen=True, kw_only=True)
class R2PlaceRecord:
    host_id: str  # hosts.toml key of a docker host
    image_id: str | None  # image id the last readiness check saw
    preflight_ok: bool | None  # None: never checked
    preflight_stage: R2PreflightStage | None  # first failing step (None when ok)
    preflight_detail: str | None
    preflight_at: float | None
    down: bool  # the breaker is open: no R2 job goes there
    down_reason: str | None
    down_since: float | None
    probe_n: int  # readiness checks failed while down (backoff step)
    next_probe_at: float | None
    failures: tuple[tuple[str, float], ...]  # recent (card id, time) infra failures
    updated_at: float


def _r2_place(row: Any) -> R2PlaceRecord:
    stage = row["preflight_stage"]
    try:
        stage_v = R2PreflightStage(stage) if stage is not None else None
    except ValueError:
        stage_v = None
    return R2PlaceRecord(
        host_id=row["host_id"],
        image_id=row["image_id"],
        preflight_ok=None if row["preflight_ok"] is None else bool(row["preflight_ok"]),
        preflight_stage=stage_v,
        preflight_detail=row["preflight_detail"],
        preflight_at=row["preflight_at"],
        down=bool(row["down"]),
        down_reason=row["down_reason"],
        down_since=row["down_since"],
        probe_n=int(row["probe_n"]),
        next_probe_at=row["next_probe_at"],
        failures=tuple((str(c), float(t)) for c, t in json.loads(row["failures"])),
        updated_at=row["updated_at"],
    )


def _ensure_r2_place(conn: Connection, host_id: str, t: float) -> None:
    conn.execute(
        "INSERT INTO r2_places(host_id, updated_at) VALUES (?, ?) ON CONFLICT(host_id) DO NOTHING",
        (host_id, t),
    )


def get_r2_place(conn: Connection, host_id: str) -> R2PlaceRecord | None:
    try:
        row = conn.execute("SELECT * FROM r2_places WHERE host_id = ?", (host_id,)).fetchone()
    except sqlite3.OperationalError as e:
        if _no_table(e):
            return None
        raise
    return _r2_place(row) if row else None


def list_r2_places(conn: Connection) -> list[R2PlaceRecord]:
    try:
        rows = conn.execute("SELECT * FROM r2_places ORDER BY host_id").fetchall()
    except sqlite3.OperationalError as e:
        if _no_table(e):
            return []
        raise
    return [_r2_place(r) for r in rows]


def record_r2_preflight(
    conn: Connection,
    host_id: str,
    *,
    ok: bool,
    image_id: str | None = None,
    stage: R2PreflightStage | None = None,
    detail: str | None = None,
    now: float | None = None,
) -> R2PlaceRecord:
    """Store the result of a place's free readiness check (DN-19). The breaker is not
    touched: opening or closing it is ``set_r2_down`` / ``set_r2_up`` (DN-21).
    P1a-DEFAULT: ``detail`` is cut at 300 characters."""
    t = _now(now)
    with conn:
        _ensure_r2_place(conn, host_id, t)
        conn.execute(
            "UPDATE r2_places SET image_id = COALESCE(?, image_id), preflight_ok = ?, preflight_stage = ?, "
            "preflight_detail = ?, preflight_at = ?, updated_at = ? WHERE host_id = ?",
            (
                image_id,
                int(bool(ok)),
                None if ok or stage is None else R2PreflightStage(stage).value,
                None if detail is None else detail[:300],
                t,
                t,
                host_id,
            ),
        )
        out = get_r2_place(conn, host_id)
    assert out is not None
    return out


def note_r2_failure(
    conn: Connection, host_id: str, card_id: str, *, window_s: float, now: float | None = None
) -> int:
    """Record an R2 infra failure of ``card_id`` at the place; failures older than
    ``window_s`` are dropped. Returns how many distinct cards failed there in the window
    (DN-21 opens the breaker at two or more)."""
    t = _now(now)
    with conn:
        _ensure_r2_place(conn, host_id, t)
        cur = get_r2_place(conn, host_id)
        assert cur is not None
        kept = [(c, at) for c, at in cur.failures if at > t - window_s]
        kept.append((card_id, t))
        conn.execute(
            "UPDATE r2_places SET failures = ?, updated_at = ? WHERE host_id = ?",
            (dumps([list(f) for f in kept]), t, host_id),
        )
    return len({c for c, _ in kept})


def set_r2_down(
    conn: Connection, host_id: str, reason: str, *, next_probe_at: float, now: float | None = None
) -> bool:
    """Open the place's breaker, or keep it open after another failed check (the backoff
    step ``probe_n`` goes up). Returns True only when the place was up before.
    P1a-DEFAULT: ``reason`` is cut at 300 characters."""
    t = _now(now)
    with conn:
        _ensure_r2_place(conn, host_id, t)
        cur = get_r2_place(conn, host_id)
        assert cur is not None
        conn.execute(
            "UPDATE r2_places SET down = 1, down_reason = ?, down_since = ?, probe_n = ?, next_probe_at = ?, "
            "updated_at = ? WHERE host_id = ?",
            (
                reason[:300],
                cur.down_since if cur.down else t,
                cur.probe_n + 1 if cur.down else 0,
                next_probe_at,
                t,
                host_id,
            ),
        )
    return not cur.down


def set_r2_up(conn: Connection, host_id: str, *, now: float | None = None) -> bool:
    """Close the breaker and forget the failures. Returns True when the place was down."""
    t = _now(now)
    with conn:
        _ensure_r2_place(conn, host_id, t)
        cur = get_r2_place(conn, host_id)
        assert cur is not None
        conn.execute(
            "UPDATE r2_places SET down = 0, down_reason = NULL, down_since = NULL, probe_n = 0, "
            "next_probe_at = NULL, failures = '[]', updated_at = ? WHERE host_id = ?",
            (t, host_id),
        )
    return cur.down


# ---------------------------------------------------------------------------
# R2 image facts (schema 3, r2_images; DN-19 tools, DN-32 import-shadow names)


@dataclass(frozen=True, kw_only=True)
class R2ImageRecord:
    image_id: str
    #: Import-shadowing names measured on this image together with the built-in list
    #: (DN-32); only ever grows. None: not measured yet.
    shadow_names: tuple[str, ...] | None
    shadow_probed_at: float | None
    #: Tools the readiness check looked for: name -> found (DN-19). None: not checked.
    tools: dict[str, bool] | None
    tools_checked_at: float | None
    updated_at: float


def _r2_image(row: Any) -> R2ImageRecord:
    names = _json_or_none(row["shadow_names"])
    tools = _json_or_none(row["tools"])
    return R2ImageRecord(
        image_id=row["image_id"],
        shadow_names=tuple(names) if isinstance(names, list) else None,
        shadow_probed_at=row["shadow_probed_at"],
        tools={str(k): bool(v) for k, v in tools.items()} if isinstance(tools, dict) else None,
        tools_checked_at=row["tools_checked_at"],
        updated_at=row["updated_at"],
    )


def _ensure_r2_image(conn: Connection, image_id: str, t: float) -> None:
    conn.execute(
        "INSERT INTO r2_images(image_id, updated_at) VALUES (?, ?) ON CONFLICT(image_id) DO NOTHING",
        (image_id, t),
    )


def get_r2_image(conn: Connection, image_id: str) -> R2ImageRecord | None:
    row = conn.execute("SELECT * FROM r2_images WHERE image_id = ?", (image_id,)).fetchone()
    return _r2_image(row) if row else None


def merge_image_shadow_names(
    conn: Connection, image_id: str, names: Iterable[str], *, now: float | None = None
) -> tuple[str, ...]:
    """Add measured import-shadowing names for the image (DN-32: never shrinks). Returns
    the stored list, sorted."""
    t = _now(now)
    with conn:
        _ensure_r2_image(conn, image_id, t)
        cur = get_r2_image(conn, image_id)
        assert cur is not None
        merged = tuple(sorted({*(cur.shadow_names or ()), *(str(n) for n in names)}))
        conn.execute(
            "UPDATE r2_images SET shadow_names = ?, shadow_probed_at = ?, updated_at = ? WHERE image_id = ?",
            (dumps(list(merged)), t, t, image_id),
        )
    return merged


def set_image_tools(
    conn: Connection, image_id: str, tools: Mapping[str, bool], *, now: float | None = None
) -> None:
    """Store which tools the readiness check found in the image (DN-19)."""
    t = _now(now)
    with conn:
        _ensure_r2_image(conn, image_id, t)
        conn.execute(
            "UPDATE r2_images SET tools = ?, tools_checked_at = ?, updated_at = ? WHERE image_id = ?",
            (dumps({str(k): bool(v) for k, v in tools.items()}), t, t, image_id),
        )


# ---------------------------------------------------------------------------
# Credential metadata, never the secret (schema 3, cred_meta; DN-11)


@dataclass(frozen=True, kw_only=True)
class CredMeta:
    kind: str  # protocol CRED_KINDS value, e.g. "claude-setup-token"
    added_at: float | None  # last time the person stored it; None: before this was recorded
    issued_at: float | None  # when the person says it was issued; None: unknown
    updated_at: float


def _cred_meta(row: Any) -> CredMeta:
    return CredMeta(
        kind=row["kind"], added_at=row["added_at"], issued_at=row["issued_at"], updated_at=row["updated_at"]
    )


def get_cred_meta(conn: Connection, kind: str) -> CredMeta | None:
    try:
        row = conn.execute("SELECT * FROM cred_meta WHERE kind = ?", (kind,)).fetchone()
    except sqlite3.OperationalError as e:
        if _no_table(e):
            return None
        raise
    return _cred_meta(row) if row else None


def record_cred_added(
    conn: Connection,
    kind: str,
    *,
    added_at: float | None = None,
    issued_at: float | None = None,
    now: float | None = None,
) -> CredMeta:
    """A new credential was stored (op cred_add, or setup step 2 read back from setup.json).
    ``added_at`` defaults to now. P1a-DEFAULT: ``issued_at`` defaults to ``added_at`` (a
    new token; DN-11's default issue date is today)."""
    t = _now(now)
    added = t if added_at is None else float(added_at)
    issued = added if issued_at is None else float(issued_at)
    with conn:
        conn.execute(
            "INSERT INTO cred_meta(kind, added_at, issued_at, updated_at) VALUES (?, ?, ?, ?) "
            "ON CONFLICT(kind) DO UPDATE SET added_at = excluded.added_at, issued_at = excluded.issued_at, "
            "updated_at = excluded.updated_at",
            (kind, added, issued, t),
        )
        out = get_cred_meta(conn, kind)
    assert out is not None
    return out


def set_cred_issued(conn: Connection, kind: str, issued_at: float, *, now: float | None = None) -> CredMeta:
    """The person told when a credential of unknown age was issued (asked once, DN-11)."""
    t = _now(now)
    with conn:
        conn.execute(
            "INSERT INTO cred_meta(kind, issued_at, updated_at) VALUES (?, ?, ?) "
            "ON CONFLICT(kind) DO UPDATE SET issued_at = excluded.issued_at, "
            "updated_at = excluded.updated_at",
            (kind, float(issued_at), t),
        )
        out = get_cred_meta(conn, kind)
    assert out is not None
    return out


# ---------------------------------------------------------------------------
# Manager notices: '지금 할 일' rows the manager writes (schema 3, notices; §18.1)

#: events.Level values, lowest first (orch.events imports this module, so not imported).
NOTICE_LEVELS = ("info", "warn", "high")
#: P1a-DEFAULT: cut for a stored notice text (characters). Every notice rides in the
#: board view, which has to fit one human-protocol message (MAX_MESSAGE_BYTES).
NOTICE_TEXT_STORE_MAX = 1000


@dataclass(frozen=True, kw_only=True)
class Notice:
    key: str  # stable writer-chosen key, ``notice_key(kind, target_id)``
    kind: NoticeKind
    level: str  # one of NOTICE_LEVELS
    target_id: str | None  # manager id or config name the row is about
    text_ko: str  # the row's label (Korean, manager-written, no worker text)
    op: str | None  # human protocol op the row offers; None: a step done by hand
    args: dict[str, Any]
    created_at: float
    updated_at: float


def notice_key(kind: NoticeKind, target_id: str | None = None) -> str:
    """The conventional key: one row per kind and target."""
    k = NoticeKind(kind).value
    return k if target_id is None else f"{k}:{target_id}"


def _notice(row: Any) -> Notice | None:
    try:
        kind = NoticeKind(row["kind"])
    except ValueError:  # a kind from a newer program
        return None
    args = _json_or_none(row["args"])
    return Notice(
        key=row["key"],
        kind=kind,
        level=row["level"] if row["level"] in NOTICE_LEVELS else "warn",
        target_id=row["target_id"],
        text_ko=row["text_ko"],
        op=row["op"],
        args=args if isinstance(args, dict) else {},
        created_at=row["created_at"],
        updated_at=row["updated_at"],
    )


def set_notice(
    conn: Connection,
    key: str,
    *,
    kind: NoticeKind,
    text_ko: str,
    level: str = "warn",
    target_id: str | None = None,
    op: str | None = None,
    args: Mapping[str, Any] | None = None,
    now: float | None = None,
) -> bool:
    """Show a '지금 할 일' row until ``clear_notice``. Returns True when it is new or its
    content changed (the caller emits an event then, not on every tick). ``text_ko`` is
    cut at ``NOTICE_TEXT_STORE_MAX``."""
    level = str(level)
    if level not in NOTICE_LEVELS:
        raise ValueError(f"notice level must be one of {NOTICE_LEVELS}")
    t = _now(now)
    text = str(text_ko)[:NOTICE_TEXT_STORE_MAX]
    values = (NoticeKind(kind).value, level, target_id, text, op, dumps(dict(args or {})))
    with conn:
        row = conn.execute(
            "SELECT kind, level, target_id, text_ko, op, args FROM notices WHERE key = ?", (key,)
        ).fetchone()
        if row is not None and tuple(row) == values:
            return False
        conn.execute(
            "INSERT INTO notices(key, kind, level, target_id, text_ko, op, args, created_at, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(key) DO UPDATE SET kind = excluded.kind, "
            "level = excluded.level, target_id = excluded.target_id, text_ko = excluded.text_ko, "
            "op = excluded.op, args = excluded.args, updated_at = excluded.updated_at",
            (key, *values, t, t),
        )
    return True


def clear_notice(conn: Connection, key: str) -> bool:
    with conn:
        cur = conn.execute("DELETE FROM notices WHERE key = ?", (key,))
    return cur.rowcount == 1


def clear_notices(conn: Connection, *, kind: NoticeKind | None = None, prefix: str | None = None) -> int:
    """Remove every notice of ``kind`` and/or whose key starts with ``prefix`` (one is needed)."""
    if kind is None and prefix is None:
        raise ValueError("clear_notices needs a kind or a key prefix")
    sql, args = "DELETE FROM notices WHERE 1=1", []
    if kind is not None:
        sql += " AND kind = ?"
        args.append(NoticeKind(kind).value)
    if prefix is not None:
        sql += " AND substr(key, 1, ?) = ?"
        args += [len(prefix), prefix]
    with conn:
        cur = conn.execute(sql, args)
    return cur.rowcount


def get_notice(conn: Connection, key: str) -> Notice | None:
    row = conn.execute("SELECT * FROM notices WHERE key = ?", (key,)).fetchone()
    return _notice(row) if row else None


def list_notices(conn: Connection) -> list[Notice]:
    """Every notice, highest level first, then oldest first. [] on a DB from before
    schema 3 (a read-only reader before the manager migrated)."""
    try:
        rows = conn.execute("SELECT * FROM notices ORDER BY created_at, key").fetchall()
    except sqlite3.OperationalError as e:
        if _no_table(e):
            return []
        raise
    out = [n for n in (_notice(r) for r in rows) if n is not None]
    out.sort(key=lambda n: -NOTICE_LEVELS.index(n.level))
    return out
