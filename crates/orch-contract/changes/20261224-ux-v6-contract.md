kind: additive

The second and last step after `20261224-final-contract.md`: the reasons, notices and facts that the
engine and screen work since then, and the plan in docs/collab/ux-v6-mvp-plan.md, found missing. A
proposal of Team A for both teams.

Reasons a person got as a bare "the state changed", or not at all:

- `ActionResult::WorkspacePath` also has `put_back` (at most `ActionResult::PUT_BACK_MAX`, 20),
  `put_back_left_out` and `moved_to`. `put_back` names protected files, not all files of the last
  work: those that the last work had changed and that are back as they were before it, because an
  editor runs some of them by itself. `moved_to` is where an earlier folder of the person is now.
- `undo.refused.other_work` names the branch that has not got all merged work yet: a revert there
  would take back what never arrived.
- Keys `hold.workspace.*`, `checks.stopped`, `checks.changed`, `checks.full_stop`, `undo.refused.*`,
  `undo.landing_behind`, `brief.landing.reverted_main` (the branch form,
  `brief.landing.reverted_branch`, was there), `disabled.not_available_yet` and `copy.show_files`.
  `checks.stopped` is for checks that a lost screen or the end of the manager ended; a full stop is
  told as `checks.full_stop`. `hold.workspace.broken_rule` has the code of the rule (`code`) and the
  first files (`paths`) of a fix by hand that changed what the card may not change.
- `Violation.reason`: the names and paths a rule found. `violation.intake` keeps its one argument
  `code`: a key takes exactly the arguments it had, on every peer, so the reason is a field.

To-dos:

- `TodoKind::OfferingOff`, `LimitsExhausted` and `PaidCredits`, all "for your information".
  `TodoItem.route_off` (the existing `RouteSkip`) names the route and the reason (`route.off.*`, or
  `route.skip.login_needed`), and `offering_enable` takes the id from there.
- `TodoItem.violations`: why a changed bundle of control files is refused, on a `control_apply` row
  without the action, as `violation.control_file` lines.
- Titles with the name of the CLI: `todo.credential_missing.cli.title`, `todo.cli_stopped.cli.title`
  and `todo.cli_refused.cli.title`. The three old titles stay for a row that knows no name.
- `place.blocked.processes` and `PlaceRow.free_disk_gib`.

Before the work:

- `Phase0Session.running`, new type `StageRun { started_at, eta }`, with the existing `EtaEstimate`.
- `PlanCard.notes` (at most `PlanCard::NOTES_MAX`, 7): keys `plan.note.*`.
- `blueprint_set` also takes the field `limits.time_box_min` (whole minutes, or `null` for none).
- `LandingPlan.remote_public`. It is inside `contracts`, so it is part of `Blueprint.hash` like
  `remote`; a blueprint without it keeps its hash.
- `Blueprint.one_way` and `PlanPreview.one_way`: no field means not checked, an empty list means
  checked and nothing found. `Blueprint.one_way` is not part of `Blueprint.hash`: it is a judgment
  about the design, and an approval written into it must not unsettle the confirmation it belongs to.

The UX plan:

- `TrustedBase.protected_changes` and `false_tests_blocked`; no field means not counted.
- `BriefStats.pairs`, new type `ModelPair { maker, judge, cards }`.
- `OneWayFlag.approval`: the existing `ConfirmInfo { at, by }`.
- `DiffFile.card_ids` and `card_kinds`. The engine sorts the files; there is no field for an order.
- `hold_workspace_done` takes an optional `note` (at most
  `ActionParams::WORKSPACE_NOTE_MAX_CHARS`, 2000).
- Action `card_start { card_json, folder_choice, approval_mode? }`, answered with the existing
  `ActionResult::Goal`, or with `Violations`; and `GoalRow.origin`, new type `GoalOrigin`
  (`sentence`, `single_card`).

39 message keys, all at the end of the list.

Database: `V6.sql` adds `goals.origin` and `ledger.quota_pct` (JSON text: how far the call moved each
limit window, in percentage points). Both are null in the rows that exist, and null says "never
recorded". Everything else has a place already: the approval of a hard-to-undo change belongs to its
flag in `attempts.one_way_json`, the time box and the public remote are part of the stored blueprint.

A peer of another version: every new field is of the kind of §27.1 "fields added after the contract
was fixed" and is listed in `ADDED_LATER`. `trim_for_older` now follows a type into the types inside
it, so a field of `PlanCard` also goes from the replan of a premise report, where the fields of the
first step were left in by mistake. It also trims the `result` of an action (`ux_act`) and the
`diff` answer. A row with one of the three CLI titles is not dropped: the peer gets it under the
title without the name. A screen sends `card_start`, `hold_workspace_done` with a `note` and
`limits.time_box_min` only to an engine whose `contract_match` is true.

Mock: five new scenarios of the current version, `s3_launch_hold`, `home_notices`,
`home_single_card`, `control_apply_refused` and `s5_undo_reasons`; `s3_plan_facts`,
`s1_requirements`, `hold_same_cause` and `s5_requirements` are extended (§27.13). No scenario shows
`put_back_left_out`, `disabled.not_available_yet`, `copy.show_files` or `checks.full_stop`.

Why additive: every message valid before is still valid and nothing valid before is refused. An
empty field is not written, so rows, blueprints and their hashes are byte for byte what they were.
`status_schema.json` only has the three new to-do kinds.

Not here: a classifier that finds hard-to-undo choices in a design, and the engine that runs
`card_start`; it answers with `refused`. The screens are not here either; their texts are.
