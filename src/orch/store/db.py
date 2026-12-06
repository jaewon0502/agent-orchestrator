"""Opening and migrating the manager's SQLite database (DESIGN §2.2, §19.1).

One file, WAL mode, single writer: the manager writes, the CLI opens it
read-only (P1a decision). Schema changes go through ``PRAGMA user_version``:
``MIGRATIONS[i]`` turns version ``i`` into ``i + 1``. Later phases append a new
entry; they never edit an applied one.

Transactions: ``with conn:`` on a connection from :func:`open_db` is a
*nestable* transaction. The outermost block runs ``BEGIN IMMEDIATE`` and
commits (or rolls back on an exception); inner blocks are savepoints. So DAO
functions can each use ``with conn:`` and a caller can still group several of
them into one atomic step, e.g. a state change plus its event. Outside any
block every statement autocommits.
"""

from __future__ import annotations

import os
import sqlite3
from pathlib import Path

DB_MODE = 0o600
BUSY_TIMEOUT_MS = 5000


class Connection(sqlite3.Connection):
    """sqlite3 connection whose ``with`` block is a nestable transaction."""

    def __init__(self, *args, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self._tx_depth = 0

    def __enter__(self) -> Connection:
        if self._tx_depth == 0:
            self.execute("BEGIN IMMEDIATE")
        else:
            self.execute(f"SAVEPOINT orch_sp{self._tx_depth}")
        self._tx_depth += 1
        return self

    def __exit__(self, exc_type, exc, tb) -> bool:
        self._tx_depth -= 1
        depth = self._tx_depth
        if depth > 0:
            if not self.in_transaction:
                # SQLite already rolled back the whole transaction (e.g. SQLITE_FULL).
                return False
            if exc_type is not None:
                self.execute(f"ROLLBACK TO orch_sp{depth}")
            self.execute(f"RELEASE orch_sp{depth}")
            return False
        if exc_type is not None:
            self._rollback_quietly()
            return False
        try:
            self.execute("COMMIT")
        except BaseException:
            self._rollback_quietly()
            raise
        return False

    def _rollback_quietly(self) -> None:
        if self.in_transaction:
            try:
                self.execute("ROLLBACK")
            except sqlite3.Error:
                pass


def open_db(path: str | os.PathLike[str], *, readonly: bool = False) -> Connection:
    """Open the DB with WAL, foreign keys, a busy timeout and ``sqlite3.Row`` rows.

    Read-write: creates the file with mode 0600 when missing. P1a-DEFAULT: an
    existing file open to group or others is tightened to 0600 (the manager owns
    it; §19.1). SQLite gives the -wal
    and -shm files the same mode. Read-only: opens ``file:...?mode=ro`` and sets
    ``query_only``; the file must exist.
    """
    p = Path(path).absolute()
    if readonly:
        if not p.is_file():
            raise FileNotFoundError(f"DB가 없습니다: {p}")
        conn = sqlite3.connect(
            p.as_uri() + "?mode=ro",
            uri=True,
            timeout=BUSY_TIMEOUT_MS / 1000,
            isolation_level=None,
            factory=Connection,
        )
    else:
        fd = os.open(p, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, DB_MODE)
        try:
            if os.fstat(fd).st_mode & 0o077:
                os.fchmod(fd, DB_MODE)
        finally:
            os.close(fd)
        conn = sqlite3.connect(p, timeout=BUSY_TIMEOUT_MS / 1000, isolation_level=None, factory=Connection)
    assert isinstance(conn, Connection)
    conn.row_factory = sqlite3.Row
    conn.execute(f"PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}")
    conn.execute("PRAGMA foreign_keys = ON")
    if readonly:
        conn.execute("PRAGMA query_only = ON")
    else:
        # synchronous stays FULL (the default): the §2.1 two-phase merge record must be
        # on disk before the CAS update-ref runs, even across a power loss.
        conn.execute("PRAGMA journal_mode = WAL")
    return conn


def user_version(conn: sqlite3.Connection) -> int:
    return int(conn.execute("PRAGMA user_version").fetchone()[0])


def migrate(conn: Connection) -> int:
    """Bring the schema to :data:`SCHEMA_VERSION`. Idempotent; returns the version.

    Each step runs in its own transaction and re-reads the version inside it,
    so two processes migrating at once do not apply a step twice.
    """
    current = user_version(conn)
    if current > SCHEMA_VERSION:
        raise RuntimeError(
            f"DB 스키마 {current}이(가) 이 프로그램({SCHEMA_VERSION})보다 새 버전입니다. 프로그램을 올리세요"
        )
    for version, script in enumerate(MIGRATIONS, start=1):
        if version <= current:
            continue
        with conn:
            if user_version(conn) >= version:
                continue
            for stmt in _statements(script):
                conn.execute(stmt)
            conn.execute(f"PRAGMA user_version = {version}")
    return user_version(conn)


def _statements(script: str) -> list[str]:
    """Split a migration script into single statements (no triggers in our schema)."""
    out: list[str] = []
    buf = ""
    for line in script.splitlines(keepends=True):
        buf += line
        if sqlite3.complete_statement(buf):
            if buf.strip():
                out.append(buf.strip())
            buf = ""
    if buf.strip():
        raise ValueError(f"incomplete SQL statement in migration: {buf.strip()[:80]!r}")
    return out


# ---------------------------------------------------------------------------
# Schema. Version 1 is the full P1a schema (§2.2, §14 P1a).
#
# Conventions: ids are manager-issued text ids (orch.ids); times are float epoch
# seconds; tuples and dicts are JSON text; enum columns hold StrEnum values and
# are checked in Python, not by CHECK constraints, so later phases can add
# values without rebuilding tables.

_V1 = """
CREATE TABLE id_counters (
    kind TEXT PRIMARY KEY,
    last INTEGER NOT NULL
);

CREATE TABLE kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at REAL NOT NULL
);

CREATE TABLE repos (
    id TEXT PRIMARY KEY,
    source_path TEXT NOT NULL UNIQUE,
    canonical_path TEXT NOT NULL,
    default_branch TEXT NOT NULL,
    remote_url TEXT,
    public INTEGER,
    created_at REAL NOT NULL
);

CREATE TABLE goals (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    prompt TEXT NOT NULL,
    state TEXT NOT NULL,
    milestone TEXT,
    allowed_effects TEXT NOT NULL,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX goals_repo ON goals(repo_id);
CREATE INDEX goals_state ON goals(state);

CREATE TABLE lineages (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    owns_paths TEXT NOT NULL,
    test_ids TEXT NOT NULL,
    strikes INTEGER NOT NULL DEFAULT 0,
    superseded_streak INTEGER NOT NULL DEFAULT 0,
    held INTEGER NOT NULL DEFAULT 0,
    hold_reason TEXT,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX lineages_repo ON lineages(repo_id);

CREATE TABLE cards (
    id TEXT PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    repo_id TEXT NOT NULL REFERENCES repos(id),
    lineage_id TEXT NOT NULL REFERENCES lineages(id),
    slug TEXT NOT NULL,
    kind TEXT NOT NULL,
    spec TEXT NOT NULL,
    state TEXT NOT NULL,
    acceptance_ref TEXT,
    acceptance_hashes TEXT NOT NULL DEFAULT '[]',
    hold_reason TEXT,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    UNIQUE (goal_id, slug)
);
CREATE INDEX cards_repo_state ON cards(repo_id, state);
CREATE INDEX cards_state ON cards(state);
CREATE INDEX cards_lineage ON cards(lineage_id);

CREATE TABLE card_deps (
    card_id TEXT NOT NULL REFERENCES cards(id),
    depends_on TEXT NOT NULL REFERENCES cards(id),
    PRIMARY KEY (card_id, depends_on)
);
CREATE INDEX card_deps_reverse ON card_deps(depends_on);

CREATE TABLE offerings (
    id TEXT PRIMARY KEY,
    harness TEXT NOT NULL,
    route TEXT NOT NULL,
    model_alias TEXT NOT NULL,
    model TEXT NOT NULL,
    effort TEXT,
    model_vendor TEXT NOT NULL,
    limit_owner TEXT NOT NULL,
    in_config INTEGER NOT NULL DEFAULT 1,
    disabled INTEGER NOT NULL DEFAULT 0,
    disabled_reason TEXT,
    updated_at REAL NOT NULL
);

CREATE TABLE limit_state (
    limit_owner TEXT NOT NULL,
    window_name TEXT NOT NULL,
    exhausted_until REAL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (limit_owner, window_name)
);

CREATE TABLE attempts (
    id TEXT PRIMARY KEY,
    card_id TEXT NOT NULL REFERENCES cards(id),
    lineage_id TEXT NOT NULL REFERENCES lineages(id),
    role TEXT NOT NULL,
    offering_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    start_tree TEXT NOT NULL,
    started_at REAL NOT NULL,
    ended_at REAL,
    outcome TEXT,
    reason TEXT,
    result_tree TEXT,
    pgid INTEGER,
    counts_as_failure INTEGER NOT NULL DEFAULT 0,
    served_model TEXT,
    tokens_in INTEGER,
    tokens_out INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    usd_est REAL
);
CREATE INDEX attempts_card ON attempts(card_id, started_at);
CREATE INDEX attempts_running ON attempts(started_at) WHERE ended_at IS NULL;

CREATE TABLE verdicts (
    id TEXT PRIMARY KEY,
    card_id TEXT NOT NULL REFERENCES cards(id),
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    head_sha TEXT NOT NULL,
    patch_id TEXT NOT NULL,
    diff_sha256 TEXT NOT NULL,
    verifier_offering TEXT NOT NULL,
    served_model TEXT,
    diversity TEXT NOT NULL,
    rubric_version TEXT NOT NULL,
    verdict TEXT NOT NULL,
    findings TEXT NOT NULL,
    repro_tests TEXT NOT NULL,
    cost_usd REAL,
    created_at REAL NOT NULL
);
CREATE INDEX verdicts_card_patch ON verdicts(card_id, patch_id);

CREATE TABLE merges (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    card_id TEXT NOT NULL REFERENCES cards(id),
    status TEXT NOT NULL,
    candidate_sha TEXT,
    expected_old_sha TEXT,
    patch_id TEXT,
    reason TEXT,
    enqueued_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    merged_at REAL
);
CREATE INDEX merges_repo_status ON merges(repo_id, status, enqueued_at);
CREATE INDEX merges_card ON merges(card_id);

CREATE TABLE ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    attempt_id TEXT,
    offering_id TEXT NOT NULL,
    served_model TEXT,
    tokens_in INTEGER NOT NULL DEFAULT 0,
    tokens_out INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    usd_est REAL,
    duration_s REAL
);
CREATE INDEX ledger_attempt ON ledger(attempt_id);
CREATE INDEX ledger_offering_ts ON ledger(offering_id, ts);

CREATE TABLE events (
    n INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    ts REAL NOT NULL,
    kind TEXT NOT NULL,
    level TEXT NOT NULL,
    subject_ids TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX events_level ON events(level, n);

CREATE TABLE hosts (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    config TEXT NOT NULL,
    in_config INTEGER NOT NULL DEFAULT 1,
    updated_at REAL NOT NULL
);

CREATE TABLE host_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id TEXT NOT NULL,
    ts REAL NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX host_samples_host_ts ON host_samples(host_id, ts);

CREATE TABLE policy_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    hash TEXT NOT NULL,
    files TEXT NOT NULL,
    applied_at REAL NOT NULL,
    signature TEXT
);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    level TEXT NOT NULL,
    subject_ids TEXT NOT NULL,
    text TEXT NOT NULL,
    delivered_at REAL
);

CREATE TABLE inbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    sender TEXT NOT NULL,
    recipient TEXT NOT NULL,
    text TEXT NOT NULL,
    state TEXT NOT NULL,
    updated_at REAL NOT NULL
);

CREATE TABLE stops (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL,
    target TEXT,
    created_at REAL NOT NULL,
    cleared_at REAL
);
CREATE INDEX stops_active ON stops(scope, target) WHERE cleared_at IS NULL;
"""

#: Version 2 (review round 4): a verdict's git-version- and base-independent content id
#: (``gitops.content_id``). P1a-DEFAULT: rows made before it keep NULL and are matched on
#: ``patch_id`` as before.
_V2 = """
ALTER TABLE verdicts ADD COLUMN content_id TEXT;
CREATE INDEX verdicts_card_content ON verdicts(card_id, content_id);
"""

#: Version 3 (code-enforcement round, 2026-12-07): the shared foundation of the do-now
#: items. New columns are NULL on old rows, which keeps the behaviour from before them.
#:
#: - cards: why a card is held, and for a card problem what was true then (DN-02, DN-17).
#: - attempts: content id (DN-01), actual size (DN-40), scope-rule facts of the latest
#:   snapshot (DN-03), an agy 429 that ended with quota left (DN-12), end mark (DN-15).
#: - card_retry: retry and judge-exclusion state across a restart (DN-07).
#: - lineage_strikes: which card (and test ids) got each strike (DN-30). Existing strike
#:   counts get one row each with card_id NULL, so a lineage's ``strikes`` always equals
#:   its open rows.
#: - judge_problems: problem codes per judge run and offering (§8.6; DN-08, DN-12, DN-26).
#: - check_results: clean R2 results keyed by tree and check config (DN-13, DN-18).
#: - r2_places / r2_images: readiness check, per-place breaker, image facts (DN-19,
#:   DN-21, DN-32).
#: - cred_meta: when a credential was added and issued, never the secret (DN-11).
#: - notices: manager-written '지금 할 일' rows (DN-06, 09, 10, 11, 13, 19, 21, 24).
_V3 = """
ALTER TABLE cards ADD COLUMN hold_kind TEXT;
ALTER TABLE cards ADD COLUMN hold_fingerprint TEXT;
ALTER TABLE cards ADD COLUMN hold_facts TEXT;

ALTER TABLE attempts ADD COLUMN content_id TEXT;
ALTER TABLE attempts ADD COLUMN size_actual TEXT;
ALTER TABLE attempts ADD COLUMN scope_facts TEXT;
ALTER TABLE attempts ADD COLUMN agy_429_quota_left INTEGER;
ALTER TABLE attempts ADD COLUMN end_mark TEXT;

CREATE TABLE card_retry (
    card_id TEXT PRIMARY KEY REFERENCES cards(id),
    blocked_vendors TEXT NOT NULL DEFAULT '[]',
    avoid TEXT NOT NULL DEFAULT '[]',
    not_before REAL NOT NULL DEFAULT 0,
    judge_excluded TEXT NOT NULL DEFAULT '{}',
    updated_at REAL NOT NULL
);

CREATE TABLE lineage_strikes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    lineage_id TEXT NOT NULL REFERENCES lineages(id),
    card_id TEXT REFERENCES cards(id),
    test_ids TEXT NOT NULL DEFAULT '[]',
    attempt_id TEXT,
    verdict_id TEXT,
    reason TEXT,
    created_at REAL NOT NULL,
    cleared_at REAL
);
CREATE INDEX lineage_strikes_open ON lineage_strikes(lineage_id) WHERE cleared_at IS NULL;
INSERT INTO lineage_strikes(lineage_id, created_at)
WITH RECURSIVE n(i) AS (
    SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < (SELECT MAX(strikes) FROM lineages)
)
SELECT l.id, l.updated_at FROM lineages l JOIN n ON n.i <= l.strikes ORDER BY l.rowid, n.i;

CREATE TABLE judge_problems (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    card_id TEXT NOT NULL REFERENCES cards(id),
    attempt_id TEXT NOT NULL,
    candidate_sha TEXT,
    offering_id TEXT NOT NULL,
    verdict_id TEXT,
    code TEXT NOT NULL,
    detail TEXT,
    created_at REAL NOT NULL
);
CREATE INDEX judge_problems_card ON judge_problems(card_id, code);
CREATE INDEX judge_problems_offering ON judge_problems(offering_id, code);

CREATE TABLE check_results (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id TEXT NOT NULL REFERENCES repos(id),
    purpose TEXT NOT NULL,
    from_tree TEXT NOT NULL DEFAULT '',
    tree TEXT NOT NULL,
    config_key TEXT NOT NULL,
    outcome TEXT NOT NULL,
    report TEXT NOT NULL DEFAULT '{}',
    card_id TEXT,
    attempt_id TEXT,
    checked_at REAL NOT NULL
);
CREATE UNIQUE INDEX check_results_key ON check_results(repo_id, purpose, from_tree, tree, config_key);
CREATE INDEX check_results_age ON check_results(checked_at);

CREATE TABLE r2_places (
    host_id TEXT PRIMARY KEY,
    image_id TEXT,
    preflight_ok INTEGER,
    preflight_stage TEXT,
    preflight_detail TEXT,
    preflight_at REAL,
    down INTEGER NOT NULL DEFAULT 0,
    down_reason TEXT,
    down_since REAL,
    probe_n INTEGER NOT NULL DEFAULT 0,
    next_probe_at REAL,
    failures TEXT NOT NULL DEFAULT '[]',
    updated_at REAL NOT NULL
);

CREATE TABLE r2_images (
    image_id TEXT PRIMARY KEY,
    shadow_names TEXT,
    shadow_probed_at REAL,
    tools TEXT,
    tools_checked_at REAL,
    updated_at REAL NOT NULL
);

CREATE TABLE cred_meta (
    kind TEXT PRIMARY KEY,
    added_at REAL,
    issued_at REAL,
    updated_at REAL NOT NULL
);

CREATE TABLE notices (
    key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    level TEXT NOT NULL,
    target_id TEXT,
    text_ko TEXT NOT NULL,
    op TEXT,
    args TEXT NOT NULL DEFAULT '{}',
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
"""

#: ``MIGRATIONS[i]`` upgrades version ``i`` to ``i + 1``. Append only.
MIGRATIONS: tuple[str, ...] = (_V1, _V2, _V3)
SCHEMA_VERSION = len(MIGRATIONS)
