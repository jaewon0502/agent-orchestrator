kind: additive

Message keys for every field that carries a message, and one fixed argument set per key
(`c/message-keys`, DESIGN.md §27.12). `MessageKey` grows from 171 to 506 members; no existing
member changes its value.

- New families: `brief.*` (banners, briefing items, landing results, the trusted-base lines);
  `onboard.*` (terminal select-bypass hints, `onboard.check.<code>` and `onboard.fix.<code>` shared
  by `Blocker` and the doctor findings, proposal warnings, `onboard.suspend.*`, the promote step
  labels `onboard.promote_step.*` and details `onboard.promote.<step>.*`); `premise.*`; `arena.*`;
  `stage.*` (card stage names and one-line results, one key per guardrail kind, gate-weakening kind
  and not-run reason); `proof.title.*`, `proof.how.*` and the feed lines `proof.progress`,
  `proof.progress_shots`, `proof.failed_required`, `proof.flaky`, `proof.optional_failed`;
  `one_way.waiting`; `route.skip.*`; `receipt.*`; `diagnosis.*` (the 3-tab summary lines, same
  gate, recommendation, route option); `view.<query>` (one per `QUERIES` name) and `copy.*`;
  `value.*` (setting and choice option labels, including `value.vendor.<vendor>`,
  `value.offering` and `value.pin_auto`); `confirm.*` (confirm-modal titles that show facts,
  `confirm.setting.*` for a weakening settings change); `playbook.signal.*`; `prepare.detail.*`;
  `violation.*`; `eta.overrun.*`; `skill.host_only.*`; `autocomplete.*`; `place.blocked.*`;
  `disabled.*`; `notify.*`; `lesson.setup.<guardrail kind>`; and the to-do title variants
  `todo.unhold.{premise,blocked,one_way,human_undo}.title`,
  `todo.briefing_unread.{away,morning}.title` and `todo.proof_failed.optional.title`.
- `MessageKey::args()` and `MessageKey::text_args()` give, sorted, the names the engine sends with
  each key: in `args` (`Scalar`) only engine values (ids, setting names, enum codes, numbers,
  numeric strings), in `text_args` (`DisplayText` with its real origin) the text a person, a model
  or a worker wrote (paths, routes, selectors, test ids, field names, stub names, lineage names,
  matched words, proof-step subjects). A locale string may print a subset. When the wording
  depends on a value, the value is in the key instead (approve or reject, guardrail kind, verdict
  and so on).
- Existing keys keep their meaning. Those the scenarios send with args get a fixed set (text args
  after the semicolon): `todo.unhold.title{card, lineage_id, strikes; lineage}`,
  `todo.package_request.title` and `todo.package_auto_installed.title{card_id, change, ecosystem,
  name, version_spec}`, `todo.one_way_review.title{card}`, `todo.proof_failed.title{failed, flaky,
  milestone, not_run, total}`, `todo.hillclimb_decision.title{best, experiments, metric, target}`,
  `todo.briefing_unread.title{goal_id}`, `todo.skills_confirm.title{changed, new}`,
  `one_way.data_format.why{; field_from, field_to}` (text args now),
  `one_way.data_format.undo{cards}` and `lesson.{lint_rule,type_rule,architecture,test}{cards,
  occurrences}`. Every other existing key, `setting.*` included, takes no args.
- Rules (§27.12): no key is a dot-prefix of another (the locale files use flat dotted TOML keys,
  hence `proof.title.*` next to `proof.screenshot`); a list of engine ids is joined with ", " into
  one str arg (`receipt.applied{card_ids}`); time and size values are numeric strings in the key's
  unit (`resets_local` "14:00", `runtime_min`, `runtime_limit_h`, `memory_gb`, `memory_limit_gb`,
  `usd`); the keys of `PlainMessageRef` fields, `ActivityLine.stage` and `Notification.title` take
  no `text_args`. Badges, the recovery banner and other text drawn from typed `Snapshot` fields
  stay TUI text, so there is no `badge.*` key.
- `tests/message_keys.rs` checks the key names, the two tables, `view.<query>` against `QUERIES`,
  `onboard.fix.<code>` against `onboard.check.<code>`, that the per-reason and per-kind
  families name the same values, and that the members of one family take one argument set.
