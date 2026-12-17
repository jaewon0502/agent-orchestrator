kind: additive

0-B reducer and limit rows (`c/contract-reduce`).

- `UxEvent` envelope added to `event` (it was missing from `c/contract-types`).
- `derive_limit_row(account, latest, concurrency_cap, now)` (DESIGN.md §27.3, `U44`): exact up to
  30 minutes after the observation, then lower bound until `resets_at`, otherwise unknown; a
  window that has reset is unknown however recent the observation; an account never observed is
  one unknown row with `window = None` and the CLI's quota source. `concurrency_cap` is kept only
  on unknown rows. `safety_from_knowledge` gives `LimitSafety::Unknown` for unknown rows;
  `LimitSafety::pauses_countdown` is true only for `may_spill_api` (§27.14).
- `reduce(&Snapshot, &UxEvent) -> Result<Snapshot, ReduceError>` and `reduce_all` (§27.6). The
  design writes `-> Snapshot`; the error is what tells the caller to resync. Refused: another
  run, a `seq` that is not the next one, `resync_required`, an event naming a goal / card /
  to-do item / phase-0 session the snapshot lacks, a `goal_phase` whose `prev` is not the held
  phase, `activity` of an attempt that is neither the card's nor its arena peer, a `todo_upsert`
  with a lower `version`.
- Effects the design leaves open, chosen here: `goal_phase` out of screens 0 to 3 drops the
  goal's phase-0 session (`is_phase0`); a `todo_upsert` moves the item to the list of its
  urgency; `prepare_progress` creates `prepare` if absent and sets `failed_detail` only on a
  failure; `briefing_ready` counts `unread_briefings` and sets the goal's `briefing_id`;
  `m1_preview_ready` sets `preview_ready`; `receipt`, `merged`, `landing`, `undo` and the
  quality signals change only `seq` and `at`.
