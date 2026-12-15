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
