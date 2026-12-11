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
