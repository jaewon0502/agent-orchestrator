kind: additive

`goal_upsert` no longer changes a held goal's phase (`c/contract-reducer-expiry`, DESIGN.md
§27.6). `reduce` replaced the whole goal row, so a `goal_upsert` could move a goal from `intake`
to `running` with no `prev` check and leave its phase-0 session behind, or keep the session in
the old phase. Only `goal_phase` checks `prev` and moves or drops the session.

- `ReduceError::PhaseViaUpsert { goal_id, have, got }`: a `goal_upsert` for a goal the snapshot
  has, with a `phase` other than the held one, is refused, and the caller resyncs as after every
  other refusal. The same phase replaces the row as before; a goal the snapshot does not have yet
  arrives in any phase.
- The engine sends `goal_phase` first and then the row in its new phase, as every scenario
  already does: replaying the 73 scenarios (the script, then every response's events in file
  order) meets 54 `goal_upsert` events and none changes a phase, and every Mock flow test still
  passes.
- One consumer test sent such an event when this note was written: Team B's
  `the_selected_choice_keeps_its_own_confirmation_policy` in `crates/orch-tui/tests/hillclimb.rs`
  (PR #57, not on main yet) scripted a `goal_upsert` that moved `G1` from `running` to `done`. Its
  replacement is `{"kind":"goal_phase","goal_id":"G1","prev":"running","phase":"done"}`, which
  the reducer accepts both before and after this note, so the test can change on either side of
  this PR.
- Why additive: `ReduceError` is `#[non_exhaustive]`, so every match outside the crate already
  has a `_` arm and the new variant breaks no build, and nothing on the wire changes. The only
  stream now refused is one the engine must not send and no scenario sends; the hand-built test
  stream above is the one place that sent it. A screen that meets it resyncs instead of drawing a
  phase-0 session for a running goal.
