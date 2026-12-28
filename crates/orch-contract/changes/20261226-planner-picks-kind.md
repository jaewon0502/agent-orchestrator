kind: additive

One message key at the end of the list, no new type or field. A proposal of Team A for both teams.

- `playbook.signal.no_scorer` (`PlaybookGuess.reason`, `Blueprint.playbook_reason`): the goal asks
  for a better number, but there is no scoring script and holdout to measure one with (§8.7), so
  the work is not taken for a hillclimb. `playbook.signal.none` would say that the goal gave no clue.
- `Phase0Session.playbook_guess` holds what the call for the questions chose once it answered. Until
  then it is the first guess from the person's words, as before. A choice that differs from the guess
  has the reason `playbook.signal.model_differs`, which was there and never sent.
- `blueprint_set_playbook` has the design made again for the new playbook (§25.2, §27.5). The version
  it makes at once cannot be confirmed until then, as after `blueprint_revise`. The answer stays
  `done`, since that version is stored by then; `Phase0Session.running` shows the call.

The engine does not do the last two yet; its own change comes after this one. Until then
`playbook_guess` stays the guess from the words, no design is made again after `k`, and the version
of `k` can be confirmed at once. Nor does the engine send `playbook.signal.no_scorer` yet.

A peer of another version gets `playbook.signal.none` for the new key (`trim_for_older`).

Mock: `s1_playbook_auto` shows the redraft after `k` and the refused confirmation before it.

Why additive: every message valid before is still valid.
