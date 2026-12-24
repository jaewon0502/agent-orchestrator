-- Version 5 (DESIGN.md §32.1): facts of the final design that no existing column can hold. The
-- quality tables that the comment of version 4 announced for this version come in a later one.
--
-- Conventions as in version 4. Every new column is NULL on old rows, and NULL means that nobody
-- recorded it: an old ledger row does not say whether it was paid for.
-- db.rs runs this script in one transaction and then sets user_version to 5.

-- goals: the finished goal a follow-up continues (Blueprint.follows_goal), and when and by whom
-- one usable model was accepted for the goal (GoalRow.single_judge). Both or neither are set.
ALTER TABLE goals ADD COLUMN follows_goal TEXT REFERENCES goals(id);
ALTER TABLE goals ADD COLUMN single_judge_at REAL;
ALTER TABLE goals ADD COLUMN single_judge_by TEXT;

-- attempts: the largest memory footprint measured over the attempt's processes, in bytes
-- (§17.3).
ALTER TABLE attempts ADD COLUMN peak_bytes INTEGER;

-- ledger: the goal of a call that has no attempt (role_tag 'plan'), and whether the call was paid
-- for beyond a subscription (1: credits or an API key, 0: inside the subscription).
ALTER TABLE ledger ADD COLUMN goal_id TEXT REFERENCES goals(id);
ALTER TABLE ledger ADD COLUMN paid INTEGER;
CREATE INDEX ledger_goal ON ledger(goal_id);
