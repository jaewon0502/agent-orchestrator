kind: additive

Three rules of DESIGN.md §27.5 the S5b engine needs before it answers screens 0 to 3 (S5b
decisions 6 and 28). No type and no JSON shape changes.

- Actions that take no `goal_id` (`phase0_answer`, `phase0_questions_done`, `phase0_cancel`, the
  seven `blueprint_` actions, the four `prepare_` actions and the five `launch_` actions) choose
  their goal with `target{kind: goal, id}`. `target` may be left out only while one goal is in a
  phase that takes the action. With more than one and no `target`, with a `target` that is not a
  goal, or with an `expect.blueprint.goal_id` that is not the target, the engine answers
  `rejected` (`bad_request`); a goal that has left that phase is `stale`. This is what the TUI
  already sends; a `goal_id` param would change every one of these requests.
- `phase0_start` answers `accepted` with the new goal as `result` (`ActionResult::Goal`) and no
  `effects` but that goal. The goal and its session come in the events that follow. A receiver
  takes `done` the same way. `orch "문장"` sends `target{kind: repo, id}`, so it starts a goal
  only in a registered repository; a folder orch does not know goes to screen 0.
- `folder{path}` takes an absolute path. The resident engine does not share the screen's working
  directory, so it answers a relative path with `kind = refused`.

The Mock already answered this way (`s0_plain_folder`); a Mock test now checks every scripted
`phase0_start` answer against the second rule.
