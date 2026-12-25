-- Version 6 (DESIGN.md §32.1): two facts of docs/collab/ux-v6-mvp-plan.md that no existing column
-- can hold.
--
-- Conventions as in version 5: every new column is NULL on old rows, and NULL means that nobody
-- recorded it.
-- db.rs runs this script in one transaction and then sets user_version to 6.

-- goals: how the goal began (GoalRow.origin): 'sentence' (screen 0) or 'single_card' (one card the
-- person wrote).
ALTER TABLE goals ADD COLUMN origin TEXT;

-- ledger: how far this call moved each limit window of its account, as a JSON object from the
-- name of the window to percentage points, for example {"5h": 1.5, "7d": 0.2}. A window that was not
-- read before and after the call is not in it.
ALTER TABLE ledger ADD COLUMN quota_pct TEXT;
