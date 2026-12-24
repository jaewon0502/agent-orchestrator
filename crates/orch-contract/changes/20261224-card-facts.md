kind: additive

Facts the engine already keeps and no screen could read, one action and one setting
(docs/collab/2alpha-contract-gaps.md 1.1, 1.3 and 1.8). A proposal of Team A for both teams.

Types:

- `CardRow.hold_reason: Option<DisplayText>` (§27.3): why the card is held, as the engine stored
  it: secrets masked, at most 300 characters. The sentence may quote a worker, a test or a judge
  and the store does not say which, so its origin is `worker`. It stands on the card row and not
  in `HoldBrief`, because a new field there breaks every test that builds a `HoldBrief`.
- `CardRow.retry_at: Option<f64>`: the time before which the engine does not try the card again: the
  stored back-off of the card, or for a card in judging the earliest end of a judge's exclusion.
  `stall.reason = retry_at` always comes with it, and a stored 0 or a time already past is `None`.
- `CardRow.stall: Option<StallReason>`, new types `StallReason { class, reason, blocked_by }`,
  `StallClass` and `StallCode`: why an unfinished card does not move. The words are the ones PR #339
  sends as text in `ActivityLine.object` (`<class>:<reason> [card or time]`); the card is now in
  `blocked_by` and the time in `retry_at`. `worker_limit` is new: as many workers run as
  the person allowed. Both enums keep a word they do not know (`Other`), so a longer list needs no
  new contract to be read, and both refuse anything but `[a-z0-9_]{1,64}` when reading and when
  writing. `StallCode::class` and `StallCode::names_a_card` are the table. The text form goes away
  in steps: the engine sends both, the screen takes `stall` where a row has it and the text only
  where it has not, and the engine stops sending the text in a PR after the screen has switched.
- `StatusJson.stalled: Option<Vec<StalledCard>>`, new type `StalledCard { goal_id, card_id, stall,
  retry_at }` (§27.4): the same reasons for `orch status --json`. `orch-client` fills it from the
  card rows. The key is missing when no card has a reason, when no engine answers, and when the
  engine sends no reasons because its contract version is not that of `orch` (an engine that still
  runs after an update), so a missing key alone does not say that no card is stuck. No free text
  goes in. `status_schema.json` has the new definitions, and `stalled` is its one key that is not
  required.
- `AttemptBrief.failed_tests_left_out: Option<i64>` (§27.10): how many failed tests are not named.
  `failed_tests` now has its bounds: `FAILED_TESTS_MAX` (20) names of `FAILED_TEST_MAX_CHARS` (200).
- `ActionKind::BlueprintHold`, `blueprint_hold { goal_id }` (§27.5): stops the `Auto` countdown of
  a blueprint. No confirmation. The stop shows as the `countdown` event without a deadline. It is
  the one action of screens 0 to 3 whose goal is in the params: `target` may be left out, also with
  two goals on screen 1. A `target` that names another goal is `rejected` (`bad_request`), as for
  `undo_goal`, and so is such an `expect.blueprint`.
- `SettingKey::MemoryMaxWorkers`, `memory.max_workers` (§27.10): `"auto"` or a whole number from 1
  up, one scalar. The number is an upper limit under the same memory protection, so no change of
  it weakens anything and there is no `confirm.setting.*` line: the ordinary modal shows the row's
  name.
- `MessageKey`: `action.blueprint_hold.label`, `setting.memory.max_workers`,
  `value.max_workers.auto`, and `value.max_workers.up_to` with the arg `value`.

The five fields are of the kind of §27.1 "fields added after the contract was fixed": `None` writes
no key, a missing key and `null` both read as `None`, and the engine sends a value only to a peer
whose `ux_hello` gave `contract_match: true`. `ADDED_LATER` in `tests/contract_types.rs` lists
them. The settings row follows the same rule: an older screen refuses the whole settings answer for
a key it does not know, so the engine leaves the row out for it.

Mock: `home_card_facts` shows the card facts, a card that waits while the one worker the person
allows is on another card and starts when that one is done, and a diagnosis with 20 names and a count,
`s1_auto_hold` the stopped countdown. `settings_default` and the four scenarios that share its rows
have the new row with `auto` and 1 to 8, and advertise the current version for it.

Why additive: every message valid before is still valid and nothing valid before is refused. An
empty field is not written, so rows and `StatusJson` without the facts are byte for byte what they
were.

Not here: the engine that fills the fields, obeys the setting and answers `blueprint_hold` (Team A),
and the screens with the Korean and English wording of the four keys (Team B, b3 locales).
