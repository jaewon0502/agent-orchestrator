"""Typed DAO functions over the P1a schema (DESIGN §2.2).

Plain SQL, no ORM. Every function takes a :class:`orch.store.db.Connection`;
every write runs inside ``with conn:``, which nests (see orch.store.db), so a
caller can group several writes into one transaction. Functions do not check
who calls them: the manager is the only writer by convention (P1a decision).

Times are float epoch seconds. Write functions take ``now`` so tests inject a
clock; ``None`` means ``time.time()``.
"""

from __future__ import annotations

import json
import time
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import asdict, dataclass
from enum import StrEnum
from typing import Any

from orch import ids
from orch.model import (
    TERMINAL_CARD_STATES,
    Acceptance,
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    Diversity,
    DoneCriterion,
    Effect,
    Expect,
    Finding,
    Goal,
    GoalState,
    MergeStatus,
    Offering,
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
    )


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
                "acceptance_ref, acceptance_hashes, hold_reason, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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


def hold_card(conn: Connection, card_id: str, reason: str, *, now: float | None = None) -> bool:
    """Hold a card (§5 three strikes, §11.1 blocked attempt). Terminal cards stay as they are."""
    ph, vals = _in(s.value for s in TERMINAL_CARD_STATES)
    with conn:
        cur = conn.execute(
            f"UPDATE cards SET state = ?, hold_reason = ?, updated_at = ? WHERE id = ? AND state NOT IN {ph}",
            [CardState.HELD.value, reason, _now(now), card_id, *vals],
        )
    return cur.rowcount == 1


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
    merge queue takes it up again (§3.1)."""
    with conn:
        if to_state is None:
            cur = conn.execute(
                "UPDATE cards SET state = CASE WHEN acceptance_ref IS NOT NULL THEN ? ELSE ? END, "
                "hold_reason = NULL, updated_at = ? WHERE id = ? AND state = ?",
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
                "UPDATE cards SET state = ?, hold_reason = NULL, updated_at = ? WHERE id = ? AND state = ?",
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


def add_strike(conn: Connection, lineage_id: str, *, now: float | None = None) -> int:
    """Count one failure that counts (§5); returns the new streak."""
    return _bump(conn, lineage_id, "strikes", now)


def reset_strikes(conn: Connection, lineage_id: str, *, now: float | None = None) -> None:
    _zero(conn, lineage_id, "strikes", now)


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
    with conn:
        cur = conn.execute(
            "UPDATE lineages SET held = 0, hold_reason = NULL, strikes = 0, superseded_streak = 0, "
            "updated_at = ? WHERE id = ?",
            (_now(now), lineage_id),
        )
        _require_row(cur.rowcount, "lineage", lineage_id)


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
    )


def insert_attempt(conn: Connection, rec: AttemptRecord) -> None:
    with conn:
        conn.execute(
            "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, "
            "start_tree, started_at, ended_at, outcome, reason, result_tree, pgid, counts_as_failure) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
