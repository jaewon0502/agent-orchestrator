kind: additive

The confirmation table of DESIGN.md §27.5 '사람 확인' (and §31 I2) moves into the contract, so
the engine and the TUI answer from one table instead of two copies (`c/confirm-policy`, S5b α05).
Nothing on the wire changes: these are Rust items only, and every JSON shape is as before.

- `ConfirmNeed { None, Enter, HumanOnly }`, ordered lowest first: no modal, the ordinary `Enter`
  modal (`needs_confirm` with `ConfirmChallenge.human_only = false`), the human-only modal
  (`human_only = true`).
- `ConfirmState { lifts_full_stop, releases_one_way_hold, setting: SettingChange }` and
  `SettingChange { Neutral, Weakens }`: what the state a request meets adds to its
  params. The engine knows all of it; a screen fills in what its snapshot shows and leaves the
  rest at the default, so it gets the least the request needs. The engine may ask for more than
  that, never for less.
- `ActionParams::confirm_need(&self, ConfirmState) -> ConfirmNeed`: the row of §27.5 for one
  request. Only `resume`, `one_way_approve` and `settings_set` read the state. The params decide
  two rows: `se4_decide` with `reject` asks for the ordinary modal, its other decisions for the
  human-only one, and `settings_set` of `run.mode` is human-only whatever it changes. Any other
  `settings_set` is human-only when it weakens the value in force and asks for the ordinary modal
  otherwise (§23.3 `strengthen`, `neutral`), so none runs without a modal.
  `ActionKind::always_human_only` keeps its meaning, and every action it names is human-only in
  every state.

One row is settled here (S5b decision 4): lifting a scoped stop (`resume` with a `scope` other
than `all`, the `resume_scope` item) needs no modal, like lifting a queue pause. The Mock
`home_stopped` and the TUI already worked this way, and §31 I2 names only the full stop. The P1a
Python reference asked for identity on any stop it lifted, and §27.5 and §26.4 said "as in v4".
§27.5 and §11.2 now say what v5 does; the §26.4 row is Team B's to change.

What a challenge is bound to is written down too (S5b decision 27): the sha256 of the request
without its `request_id` (`action`, `item_id`, `target`, `params`, `expect`) as JSON with sorted
keys, no spaces and non-ASCII characters as they are, which is the v4 `protocol.request_hash`
rule on the v5 request. The hash stays inside the engine. While the engine remembers a
response, a request sent again with the same `request_id` gets that response if its hash is the
same and `rejected` (`bad_request`) if not.

The Mock `s3_arena` answered `arena_pick` with `done` although its row asks for the ordinary
modal (§27.5 '아니요(확인 모달)'). It now answers `needs_confirm` and runs the pick on
`confirm`, as the TUI test `manual_launch_starts_arena_attempts_and_surfaces_the_split_decision`
expected of a corrected scenario.
