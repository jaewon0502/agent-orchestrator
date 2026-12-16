-- Version 4 (S5b alpha, DESIGN.md §32.1): the columns and tables the 2-alpha engine reads and
-- writes. "v4 schema" in DESIGN.md means design v4, that is SCHEMA_VERSION 3. The quality
-- tables (arenas, lessons, ratchet_baselines, spec_amendments, rule_firings) come in version 5.
--
-- Conventions as in versions 1 to 3: ids are manager-issued text ids, times are float epoch
-- seconds, booleans are INTEGER 0 or 1, lists and objects are JSON text, and enum columns hold
-- the contract's JSON values with no CHECK constraint, so a later version can add a value
-- without rebuilding a table. A new column is NULL or a backward-compatible default on old
-- rows. Foreign keys only point at rows that exist before the row that names them (goals,
-- cards, repos, attempts, merges, proof bundles), and the manager never deletes those. A text primary key
-- is declared NOT NULL: SQLite lets a primary key that is not an INTEGER hold NULL.
-- db.rs runs this script in one transaction and then sets user_version to 4.

-- goals: the phase-0 state machine (§25.0) and per-goal choices. goals.state stays as it was.
ALTER TABLE goals ADD COLUMN phase TEXT NOT NULL DEFAULT 'running';
ALTER TABLE goals ADD COLUMN approval_mode TEXT;
ALTER TABLE goals ADD COLUMN metric_scoring TEXT;
ALTER TABLE goals ADD COLUMN landing_target TEXT;
ALTER TABLE goals ADD COLUMN form TEXT;
ALTER TABLE goals ADD COLUMN model_override_json TEXT;
ALTER TABLE goals ADD COLUMN playbook TEXT;
UPDATE goals SET phase = CASE state
    WHEN 'needs_cards' THEN 'intake'
    WHEN 'done' THEN 'done'
    WHEN 'cancelled' THEN 'cancelled'
    ELSE 'running'
END;

-- Goals that were waiting for a card file when the database left version 3. They are in phase
-- 'intake' with no phase0_sessions row (phase0_waiting replaced the card file, §26), so only
-- the card-file path takes them: when their cards are accepted, one transaction sets
-- goals.state and goals.phase and deletes the goal's row here. A goal made on version 4 is
-- never listed, and an 'intake' goal with neither a session nor a row here is an error.
CREATE TABLE v3_card_file_goals (
    goal_id TEXT NOT NULL PRIMARY KEY REFERENCES goals(id)
);
INSERT INTO v3_card_file_goals (goal_id) SELECT id FROM goals WHERE state = 'needs_cards';

-- attempts: the model the CLI reported, personal skills sent, attempt mode, quality reports.
ALTER TABLE attempts ADD COLUMN reported_model TEXT;
ALTER TABLE attempts ADD COLUMN skills_used TEXT NOT NULL DEFAULT '[]';
ALTER TABLE attempts ADD COLUMN mode TEXT NOT NULL DEFAULT 'normal';
ALTER TABLE attempts ADD COLUMN one_way_json TEXT;
ALTER TABLE attempts ADD COLUMN premise_json TEXT;

-- cards: plan fields from Planner Lite, and the offering card_set_model pins for the next
-- attempt (NULL: the router chooses).
ALTER TABLE cards ADD COLUMN difficulty TEXT;
ALTER TABLE cards ADD COLUMN milestone TEXT;
ALTER TABLE cards ADD COLUMN zone_id TEXT;
ALTER TABLE cards ADD COLUMN playbook TEXT;
ALTER TABLE cards ADD COLUMN arena INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cards ADD COLUMN pinned_offering TEXT;

-- ledger: the role a row's tokens count for (VerifyShare).
ALTER TABLE ledger ADD COLUMN role_tag TEXT;

-- merges: the merge a revert undoes (NULL: an ordinary merge). Old rows stay NULL, so they
-- cannot fail foreign_keys=ON. The writer checks the rest when it stores a revert: the same
-- repo, goal and card as the merge it names, a merge that landed, and no other revert of it
-- still open.
ALTER TABLE merges ADD COLUMN revert_of TEXT REFERENCES merges(id);

-- One confirmed RepoProfile per repository (§27.10). source_display comes from
-- repos.source_path and integration_branch is always "main", so neither is stored.
CREATE TABLE repo_profiles (
    repo_id TEXT NOT NULL PRIMARY KEY REFERENCES repos(id),
    profile_version INTEGER NOT NULL,
    source_kind TEXT NOT NULL,
    default_branch TEXT NOT NULL,
    remote_json TEXT,
    form TEXT NOT NULL,
    languages_json TEXT NOT NULL DEFAULT '[]',
    manifests_json TEXT NOT NULL DEFAULT '[]',
    verification_json TEXT NOT NULL,
    env_json TEXT NOT NULL,
    guardrail_tools_json TEXT NOT NULL DEFAULT '[]',
    guardrail_gaps_json TEXT NOT NULL DEFAULT '[]',
    protected_extra TEXT NOT NULL DEFAULT '[]',
    landing_default TEXT NOT NULL,
    hash TEXT NOT NULL,
    confirmed_at REAL NOT NULL
);

-- The phase-0 parts of a Phase0Session (§27.7) that goals and blueprints do not hold.
-- Attachment bodies are files in the state directory, named by their sha256.
-- countdown_purpose NULL: no countdown. A purpose with deadline NULL: paused.
-- pins_json maps a plan card's slug to the offering card_set_model chose for it before its card
-- row exists. The transaction that inserts the cards copies each into cards.pinned_offering
-- and empties the map, and a replan drops the slugs it removes.
CREATE TABLE phase0_sessions (
    goal_id TEXT NOT NULL PRIMARY KEY REFERENCES goals(id),
    questions_json TEXT NOT NULL DEFAULT '[]',
    attachments_json TEXT NOT NULL DEFAULT '[]',
    folder_json TEXT NOT NULL,
    prepare_json TEXT,
    plan_json TEXT,
    pins_json TEXT NOT NULL DEFAULT '{}',
    failure_json TEXT,
    countdown_purpose TEXT,
    countdown_deadline REAL,
    updated_at REAL NOT NULL
);

-- Every version of a goal's Blueprint (§27.7). quality_json holds playbook, playbook_reason,
-- playbook_auto, arena, guardrails, layers, states and transitions. The estimate (eta) is not
-- stored: it is made from duration_stats when it is shown.
CREATE TABLE blueprints (
    goal_id TEXT NOT NULL REFERENCES goals(id),
    version INTEGER NOT NULL,
    hash TEXT NOT NULL,
    form TEXT NOT NULL,
    form_label_json TEXT,
    approval_mode TEXT NOT NULL,
    summary_json TEXT NOT NULL,
    contracts_json TEXT NOT NULL,
    skeleton_json TEXT NOT NULL DEFAULT '[]',
    field_origins_json TEXT NOT NULL DEFAULT '{}',
    quality_json TEXT NOT NULL,
    violations_json TEXT NOT NULL DEFAULT '[]',
    applied_skills_json TEXT NOT NULL DEFAULT '[]',
    origin TEXT NOT NULL,
    made_by_json TEXT,
    confirmed_at REAL,
    confirmed_by TEXT,
    created_at REAL NOT NULL,
    PRIMARY KEY (goal_id, version)
);

-- Package change requests from workers (§27.9), ids D...
CREATE TABLE package_requests (
    id TEXT NOT NULL PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    card_id TEXT NOT NULL REFERENCES cards(id),
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    ecosystem TEXT NOT NULL,
    name TEXT NOT NULL,
    version_spec TEXT,
    change TEXT NOT NULL,
    reason TEXT NOT NULL,
    state TEXT NOT NULL,
    decided_by TEXT,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX package_requests_state ON package_requests(state, created_at);
CREATE INDEX package_requests_card ON package_requests(card_id);

-- Feedback on a running goal, ids F...
CREATE TABLE feedbacks (
    id TEXT NOT NULL PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    text TEXT NOT NULL,
    state TEXT NOT NULL,
    affected_cards_json TEXT NOT NULL DEFAULT '[]',
    created_at REAL NOT NULL,
    applied_at REAL
);
CREATE INDEX feedbacks_goal ON feedbacks(goal_id, created_at);

-- Writes to the person's repository (§25.6). Rows are never deleted or rewritten: an undo
-- adds a row that ends 'reverted' and names the undone merge in undo_of_merge_id, and the
-- landing it undoes keeps its state (the Mock s5_undo_goal). A goal's landing_seq is the
-- row's rank by id among its landings.
CREATE TABLE landings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    repo_id TEXT NOT NULL REFERENCES repos(id),
    target TEXT NOT NULL,
    branch TEXT NOT NULL,
    remote TEXT,
    sha TEXT,
    state TEXT NOT NULL,
    undo_of_merge_id TEXT REFERENCES merges(id),
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX landings_goal ON landings(goal_id, id);

-- Briefings (§25.6, §27.10), ids B... goal_id is NULL for away and morning briefings.
CREATE TABLE briefings (
    id TEXT NOT NULL PRIMARY KEY,
    scope TEXT NOT NULL,
    goal_id TEXT REFERENCES goals(id),
    period_from REAL NOT NULL,
    period_to REAL NOT NULL,
    payload_json TEXT NOT NULL,
    read_at REAL,
    created_at REAL NOT NULL
);
CREATE INDEX briefings_goal ON briefings(goal_id);
CREATE INDEX briefings_unread ON briefings(created_at) WHERE read_at IS NULL;

-- Stage durations for estimates (U13). Append only, the writer prunes old rows.
-- model_key NULL: a stage no model runs (environment, proof). difficulty NULL: not a card.
CREATE TABLE duration_stats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    stage TEXT NOT NULL,
    model_key TEXT,
    difficulty TEXT,
    duration_s REAL NOT NULL,
    recorded_at REAL NOT NULL
);
CREATE INDEX duration_stats_key ON duration_stats(stage, model_key, difficulty, recorded_at);

-- Personal skills found by the scan (U42), ids K... path is the scanned file, the identity of
-- a skill across scans. Only a skill whose sha256 equals confirmed_sha256 goes to a worker.
CREATE TABLE personal_skills (
    id TEXT NOT NULL PRIMARY KEY,
    name TEXT NOT NULL,
    source_kind TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    sha256 TEXT NOT NULL,
    confirmed_sha256 TEXT,
    state TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    host_only_hint_json TEXT,
    updated_at REAL NOT NULL
);

-- Quota observations (U44): one row is one LimitObservation (§27.3). window_name is
-- LimitObservation.window, named as in limit_state. Append only, the writer prunes old rows.
CREATE TABLE quota_observations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account TEXT NOT NULL,
    window_name TEXT NOT NULL,
    used_frac REAL NOT NULL,
    resets_at REAL,
    observed_at REAL NOT NULL,
    source TEXT NOT NULL
);
CREATE INDEX quota_observations_key ON quota_observations(account, window_name, observed_at);

-- Proof bundles (U51): one row is one proof run, a ProofBundle (§27.10) without its artifacts.
-- playbook and unexercised_json are the values when the run was made, and a bundle with no
-- artifact is still a row. The writer inserts a bundle and its artifacts in one transaction
-- and changes neither: a rerun is a new bundle.
CREATE TABLE proof_bundles (
    id TEXT NOT NULL PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    card_id TEXT REFERENCES cards(id),
    milestone TEXT NOT NULL,
    sha TEXT NOT NULL,
    playbook TEXT NOT NULL,
    unexercised_json TEXT NOT NULL DEFAULT '[]',
    created_at REAL NOT NULL
);
CREATE INDEX proof_bundles_goal ON proof_bundles(goal_id, milestone, created_at);

-- Proof artifacts (U51): one row is one ProofArtifact (§27.10), artifact_id is id as text, and
-- a bundle's artifacts are its rows in id order. Goal, card and milestone come from the
-- bundle. file is relative to the state directory.
CREATE TABLE proof_artifacts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bundle_id TEXT NOT NULL REFERENCES proof_bundles(id),
    proof_id TEXT,
    kind TEXT NOT NULL,
    proof_path TEXT,
    title_json TEXT NOT NULL,
    how_json TEXT NOT NULL,
    command_json TEXT,
    required INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    flaky INTEGER NOT NULL DEFAULT 0,
    sha TEXT NOT NULL,
    file TEXT,
    excerpt TEXT,
    metric_json TEXT,
    created_at REAL NOT NULL
);
CREATE INDEX proof_artifacts_bundle ON proof_artifacts(bundle_id, id);
