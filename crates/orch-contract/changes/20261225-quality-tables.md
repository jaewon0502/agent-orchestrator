kind: additive

`V7.sql`, schema version 7: the five tables of the quality strategy that DESIGN §32.1 had already laid
out, `arenas`, `lessons`, `ratchet_baselines`, `spec_amendments` and `rule_firings`. A proposal of
Team A for both teams.

Two points the design left open are settled in the script and in §32.1:

- The question of a comparison (`ArenaOutcome.question`) is `arenas.question_json`.
- `rule_firings` keeps the rows of the last 30 goals, since a rule counts as idle over those.

Only the resident manager writes them. Nothing reads or writes them yet.

Why additive: the tables are new and start empty, and no row or column of an older version changes. As
with every version, an older orch refuses a database that a newer one has opened.

One more word of the open list `StallCode`: `one_way_review` (class `person`), for a card that waits
until a person lets its hard-to-undo change merge. The engine already sent it as a word that no
version knew.
