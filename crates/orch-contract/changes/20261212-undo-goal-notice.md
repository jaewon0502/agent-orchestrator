kind: additive

The notice after undoing a goal landed on its branch (U32 ②, DESIGN.md §25.6, §27.12, §27.13,
§27.14). Screen 5's whole-goal undo (`undo_goal`) on a goal landed on `orch/<goal id>` brings the
reverts to that branch as revert commits (no force push or reset), and U32 ② asks for a branch
cleanup and revert notice; no message key carried it, so `s5_undo_goal` showed none.

- `MessageKey::BriefLandingRevertedBranch` (`brief.landing.reverted_branch`), in the
  `brief.landing.*` banner family, `args` `["ref"]` (the branch name the engine made, in the same
  form as `brief.landing.done_branch` and `confirm.landing.branch`: `orch/G3`, not
  `refs/heads/orch/G3`), no `text_args`. The engine sends it as the `landing:<goal id>` banner,
  replacing the 'landed on the branch' one, with no expiry like the other landing banners: the
  branch now holds the revert commits, and the person may delete it if they do not need it.
  `MessageKey` grows from 508 to 509 members; no existing member changes its value.
- Owner decisions recorded with it (PR #63 questions 1 and 2, #42 question 1), no type change:
  `undo_goal` sends a `briefing` or `landed` goal back to `running` (the `goal_phase` event),
  every reverted card is held as `human_undo` with no strike, the landing, M1 preview and
  unread-briefing items go, and a new landing item comes with the next briefing. For U26's
  `FailureDiagnosis.recommended_route`, a company counts as used on the card only when an attempt
  of the card ran with it as the worker; a company that only judged the card is not yet used.
- Mock: `s5_undo_goal` sends the new banner; its flow test checks the key, its `ref` and that the
  banner is live after the confirm.

Nothing that decoded before changes. `status_schema.json` does not change (`StatusJson` reaches
no `MessageKey`).
