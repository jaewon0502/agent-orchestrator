kind: additive

What the rest of the final design needs from the contract, in one step, so that the engine and
screen work that follows needs no further contract PR (docs/collab/2alpha-contract-gaps.md section
2 and the gaps found between DESIGN.md and the code). A proposal of Team A for both teams.

Types, before and during planning:

- `Requirement { id, when, expect }` (§27.7) and `Blueprint.requirements`: the behaviours a person
  confirms with the blueprint, at most `Blueprint::REQUIREMENTS_MAX` (12), texts of at most 300
  characters. They are part of `Blueprint.hash` when there are any, so the hash of a blueprint
  without them stays what it was. `PlanCard.requirement_ids`: which of them a card covers.
- `Blueprint.follows_goal`: the finished goal a follow-up continues. It changes nothing that is
  built, so it is not part of the hash.
- `Phase0Session.playbook_guess`, new type `PlaybookGuess`: the first guess from the person's words
  and its reason, before there is a blueprint.
- `Phase0Session.waiting`, new type `PlanningWait { skipped, retry_at }`: no route can make the
  questions, the blueprint or the plan now, with the reason each route is passed over.
- `FailureMenu.menu = "blueprint"`: the design step failed. The four actions are the existing
  `blueprint_revise`, `blueprint_export`, `blueprint_replace` (from version 0) and
  `blueprint_cancel`; no new action was needed.
- `PrepareProgress.skipped_detail`: why a step was skipped, for example a target folder that was not
  empty.
- `PlanCard.difficulty`, `route`, `model` and `skills`: what the engine knows of a card before it
  starts. The actions that choose a model (`card_set_model`, `goal_set_models`) exist already.

Types, while a goal runs:

- `GoalRow.eta` and `CardRow.eta`: the existing `EtaEstimate`.
- `GoalRow.stage`: what the engine does for the goal and not for one card, as a `stage.*` line. The
  stages of a card go on in `ActivityLine.stage`.
- `GoalRow.single_judge: Option<ConfirmInfo>` and the action `goal_accept_single_judge { goal_id }`
  (Enter): the person accepts that one model writes and judges this goal. The red badge stays, and
  the goal lands on a branch at most (§34 item 2): a draft PR, a landing on `main` and an unattended
  landing stay refused (`error.single_judge`).
- `CardRow.size_raised`, new types `SizeRaise { from, to, reasons }` and `CardSize`: the change is
  larger than planned, so it is checked and judged as the larger size.
- `CardRow.cause_ask: Option<CauseAskState>` and `FailureDiagnosis.cause_ask`, new type `CauseAsk
  { state, asked_at, explain, failed }`: how far the question of `hold_ask_ai` is, and its answer. The
  suggested hint goes nowhere by itself.
- `StopState.scope = "repo"`: the canonical repository changed outside orch. A person cannot send
  this scope with `stop`. `TodoItem.repo_changes` lists what changed, and only `resume { scope:
  "repo", target }` takes the new state as the baseline, with the human-only confirmation
  (`ConfirmState::lifts_full_stop` covers it).
- `StallCode::RepoChanged` and `StallCode::NoCrossVerifier`, both of the class `environment`.
- `TodoItem.covers` (at most `TodoItem::COVERS_MAX`, 50) and the action `hold_retry_group
  { card_ids }` (human-only): one row for the cards held for the same cause, tried again all together
  or not at all.
- `goal_cancel { goal_id }` (Enter): gives up a goal past screens 0 to 3. What merged stays.
- `UxEventBody::Places { places }`: all rows of `Snapshot.places` for a screen that is connected.

Types, afterwards and on request:

- `Briefing.requirements`, new types `RequirementResult` and `RequirementStatus` (`met`, `not_met`,
  `not_checked`): one result for each requirement, with its cards and at most five test names.
- `Briefing.judge_notes`, new types `JudgeNote` and `NoteSeverity`: findings that stopped no merge,
  worst first, at most 20.
- `BriefStats.check_counts` and `BriefStats.change_size`, new types `CheckCounts` and `ChangeSize`.
- `landing_apply` takes an optional `branch`: the name `brief.landing.branch_moved` suggested.
- Query `card_spec { goal_id | card_id }`, answer `CardSpecView { goal_id, card_id, cards_json, hash }`:
  the cards as the text a person edits. `launch_replace_cards` and `hold_edit_card` take that hash as
  an optional `base_hash`, and are `stale` when the cards changed since.
- Query `events { goal_id?, card_id?, level?, before?, limit? }`, answer `EventPage { rows, before }` of
  `EventRow`: the event log, at most 100 rows a page.

43 message keys: the titles, confirmations and labels of the above, `repo_change.*`, `size.*`,
`cause_ask.*`, `phase0.fixed_questions` and the stages `stage.check_*`, `stage.checks_passed`,
`stage.judge_*`, `stage.merge_*` and `stage.milestone_proof*`.

Database: `V5.sql` adds `goals.follows_goal`, `goals.single_judge_at`, `goals.single_judge_by`,
`attempts.peak_bytes`, `ledger.goal_id` and `ledger.paid` with one index. Every column is null in the
rows that exist, and null says "never recorded", not zero. Requirements stay in
`blueprints.quality_json` and the answer to a question for the cause in `kv` (§32.1).

A peer of another version: all new fields are of the kind of §27.1 "fields added after the contract
was fixed" and are listed in `ADDED_LATER`. An older peer refuses a whole message for one field,
message key, action or query it does not know, so the new pure function `trim_for_older(name, value)`
leaves them out, and the engine runs every answer and event for such a peer through it: a list loses
the entries that cannot be read (a row with `todo.unhold.group.title`, for example), an optional line
becomes `null`, and a `places` event becomes `resync_required`. The answer to an action keeps its
status: a refusal it cannot read is worded `error.refused`, a `receipt` or `result` it cannot read
becomes `null`, and only a question the person could not read becomes a refusal. The function also
knows `value.vendor.openai`, which an earlier note added after the contract was fixed. In the other
direction a screen sends the new actions, parameters and queries only to an engine whose
`contract_match` is true.

Mock: nine new scenarios of the current version, `s0_no_route_waits`, `s1_requirements`,
`s1_design_failed`, `s3_plan_facts`, `home_card_stages`, `home_repo_changed`,
`home_single_judge_accepted`, `hold_same_cause` and `s5_requirements` (§27.13).

Why additive: every message valid before is still valid and nothing valid before is refused. An
empty field is not written, so rows, blueprints and their hashes, and `StatusJson` without the new
facts are byte for byte what they were. `status_schema.json` only has the two new stall reasons.

The engine already hashes, stores and reads back `Blueprint.requirements`, and reads
`Blueprint.follows_goal` from the row of the goal, so that a blueprint that has them loses nothing.

Not here: the engine that fills the fields and runs the actions and queries. Until it does, it answers
the new actions, and the three actions with `branch` or `base_hash`, with `refused` and does not leave
the parameter out. The screens are not here either; their Korean and English texts are.
