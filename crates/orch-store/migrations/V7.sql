-- Version 7 (DESIGN.md §32.1): the tables of the quality strategy that version 4 left for later.
--
-- Conventions as in version 4. All five tables are new and start empty, so nothing on old rows
-- changes. Only the resident manager writes them.
-- db.rs runs this script in one transaction and then sets user_version to 7.

-- One comparison of two candidates for a card (U53, ArenaOutcome). question_json is the key choice
-- the two candidates stand for, as the DisplayText that the design or the worker gave. winner is 0
-- or 1, NULL while nobody decided; decided_by is 'judge' or 'human'. graft_json lists what to take
-- over from the other candidate, graft_card_id the card made for that.
CREATE TABLE arenas (
    goal_id TEXT NOT NULL REFERENCES goals(id),
    card_id TEXT NOT NULL REFERENCES cards(id),
    question_json TEXT NOT NULL,
    attempt_ids_json TEXT NOT NULL,
    bundle_ids_json TEXT NOT NULL DEFAULT '[]',
    rubric_json TEXT NOT NULL DEFAULT '[]',
    judge_json TEXT,
    winner INTEGER,
    decided_by TEXT,
    graft_json TEXT NOT NULL DEFAULT '[]',
    graft_card_id TEXT REFERENCES cards(id),
    updated_at REAL NOT NULL,
    PRIMARY KEY (goal_id, card_id)
);

-- A mistake that came again and the check proposed against it (U50, LessonCandidate), ids N...
-- source is 'recurrence' or 'setup', state 'suggested', 'accepted' or 'dismissed'. A dismissed
-- signature counts its occurrences from 0 again. card_id is the card an accepted one became.
CREATE TABLE lessons (
    id TEXT NOT NULL PRIMARY KEY,
    signature TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL,
    occurrences INTEGER NOT NULL DEFAULT 0,
    guard_kind TEXT NOT NULL,
    state TEXT NOT NULL,
    summary_json TEXT NOT NULL,
    draft_card_json TEXT NOT NULL,
    card_id TEXT REFERENCES cards(id),
    evidence_json TEXT NOT NULL DEFAULT '[]',
    updated_at REAL NOT NULL
);

-- How often each guardrail rule is broken in each file of a repository that could not start clean
-- (U49, VerificationSpec.ratchet). path is relative to the repository. No card may raise a count,
-- a file without a row counts as 0, and a merge that lowers one lowers it here.
CREATE TABLE ratchet_baselines (
    repo_id TEXT NOT NULL REFERENCES repos(id),
    rule_id TEXT NOT NULL,
    path TEXT NOT NULL,
    count INTEGER NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (repo_id, rule_id, path)
);

-- One change of the pinned acceptance tests or of a card's spec while its goal ran (U54,
-- SpecAmendment). kind is 'weaken', 'neutral' or 'strengthen', decided_by 'human' or 'auto'.
CREATE TABLE spec_amendments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    card_id TEXT NOT NULL REFERENCES cards(id),
    kind TEXT NOT NULL,
    tests_json TEXT NOT NULL DEFAULT '[]',
    evidence_json TEXT NOT NULL DEFAULT '[]',
    decided_by TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE INDEX spec_amendments_goal ON spec_amendments(goal_id);

-- Every time a rule found something (U50): rule_id is the id of a guardrail rule, a rubric item or
-- a rule of an instruction template, source 'check' or 'judge'. Rows are only added. Whether a rule
-- is idle is asked of the last 30 goals, so the writer drops the rows of older goals in the
-- transaction that adds one.
CREATE TABLE rule_firings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rule_id TEXT NOT NULL,
    source TEXT NOT NULL,
    goal_id TEXT NOT NULL REFERENCES goals(id),
    attempt_id TEXT REFERENCES attempts(id),
    created_at REAL NOT NULL
);
CREATE INDEX rule_firings_goal ON rule_firings(goal_id);
