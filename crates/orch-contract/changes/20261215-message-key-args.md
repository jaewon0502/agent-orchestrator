kind: breaking

The package change, the submission format result and the person's default branch reach the screen
through the key and text arguments, not through engine args (`c/message-key-args`, DESIGN.md
§27.9, §27.12, §25.5, §25.6; review of #64). Five keys change their fixed argument sets, so a peer
on 1.x opens read-only (§27.1 판 번호). Six keys are new: `MessageKey` grows from 509 to 515
members. No key is removed or renamed.

- Package to-dos. The change (add, upgrade, remove) is the verb of the sentence, so it is in the
  key (§27.12): `todo.package_request.title` and `todo.package_auto_installed.title` now mean
  `change = add`, and `todo.package_request.{upgrade,remove}.title` and
  `todo.package_auto_installed.{upgrade,remove}.title` are new. All six take `{card_id; package}`
  (text args after the semicolon; before: `{card_id, change, ecosystem, name, version_spec}`).
  `package` is the worker's name and version spec joined into one requirement in the ecosystem's
  notation (`pandas>=2`, `leaflet@^1.9`, `libomp` without a spec), `origin = worker`: the worker
  wrote both (`missing_dependency`, §27.9), so neither travels in `args`, and a missing spec no
  longer needs a `null` arg. The ecosystem is not in the title: the TUI draws it from
  `TodoItem.package.ecosystem` on the same item (§27.12 'TUI가 그리는 글'). `PackageRequest`
  does not change.
- Submission limits. `proof.title.limit_check_submission` now means the declared format was
  checked and matched, and drops `format_ok`. The new `proof.title.limit_check_format_mismatch`
  takes the same set, `{memory_gb, memory_limit_gb, runtime_limit_h, runtime_min,
  submissions_left; file, step}`.
- Landing. The person's default branch can have any name (§25.6, §30 X2) and is a name in the
  person's repository, so it is the text arg `branch` (`origin = human`):
  `confirm.landing.main{commits; branch}` (was `{commits}`), `brief.landing.done_main{; branch}`
  (was `{ref}`) and the new `brief.item.landed_main{goal_id; branch}`. The branch names in `args`
  (`ref`, `fallback`, `suggest`) are only the ones the engine makes (`orch/<goal id>`), so
  `brief.item.landed{goal_id, ref}` now means a landing on such a branch. `value.landing.main` (a
  `PlainMessageRef`, which has no text args) and `confirm.setting.landing.default.main` (a global
  setting, so no single repository) keep no args; their wording is in the catalogs.
- Mock: every scenario states `contract_version` "2.0". The five package titles, the three
  `limit_check_submission` titles and the `confirm.landing.main` challenge send the new sets, the
  numpy upgrade in `package_request_review` uses `todo.package_request.upgrade.title`, and
  `s5_landing_main_refused_dirty` uses a default branch named `master`. No scenario sends a
  `null` arg any more.
- Tests: `tests/message_keys.rs` keeps `branch`, `package` and `version_spec` out of `args`, ties
  the package titles to `PackageChange::ALL`, pairs the two submission titles, fixes the landing
  sets, and keeps `change`, `ecosystem` and `format_ok` out of every key's `args`. The Mock tests
  check every package title in every scenario state against its request and the modal's `branch` against the folder's
  default branch.

No engine code builds these messages yet. The Team B catalogs (#64) follow the new sets in Team
B's commits. `status_schema.json` does not change (`StatusJson` reaches no `MessageKey`).
