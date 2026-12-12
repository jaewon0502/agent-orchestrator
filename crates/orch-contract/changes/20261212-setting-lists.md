kind: additive

List and map setting values (DESIGN.md §27.5, §27.10, §27.13, §27.14). `quota.save_order` (U17,
the vendors in the order the "한도 아끼기" preset spends them, default `[]`) and `parser.pins`
(U6, U9, role -> offering id, default `{}`, §32.2) had no place in `SettingRow.value` or
`settings_set.value`, which hold one `Scalar`; the settings scenarios sent `null` and no options
for both.

- `SettingRow.list: Vec<String>` and `SettingRow.map: BTreeMap<String, String>` (both default
  empty; the map refuses a key given twice) and `SettingOption.entry: Option<String>` (default
  `null`): the map key an option belongs to (the role for `parser.pins`).
- `SettingKey::shape()` (`SettingShape::{Scalar, List, Map}`): `quota.save_order` is a list,
  `parser.pins` a map, every other key a scalar. A row carries its value in the field of its
  shape: a list or map row has `value = null`, the two other fields stay empty, and only a map
  row's options have an `entry`. The decoder does not check this; the Mock tests check every
  scenario row.
- Actions `settings_set_list{key, values}` (list keys; distinct option values, `[]` clears the
  setting) and `settings_pin{role, offering_id}` (`offering_id` required, `null` unpins),
  appended to `ActionKind::ALL` (65 -> 67), with the message keys
  `action.settings_set_list.label` and `action.settings_pin.label`, no args (`MessageKey` 506 ->
  508). Neither is always human-only: the engine grades the change like `settings_set` (§23.3),
  and today both are neutral (the plain Enter modal). The save order never holds an API key: API
  keys are always spent last (U17), and a vendor left out of the list is spent after the listed
  ones and before API keys. A role pin is neutral (§23.3 item 2) even when it lowers judge
  diversity; the judge badge shows that, and nothing refuses it. The confirm `op_label` of both
  is `setting.<key>` with no args, as for a neutral `settings_set`.
- A settings request naming a key of the other shape still decodes. The engine answers it with
  `rejected` and `ActionError{code: "bad_request", message: error.bad_request}`, as it answers an
  unknown or repeated vendor, an unknown role and an offering the role does not route.
- Option labels: `value.vendor.<vendor>` (one key per vendor), `value.offering{offering_id}` and
  `value.pin_auto` (the `null` option), all from `20261212-1-message-keys.md`.

Nothing that decoded before is refused: rows without `list`, `map` or `entry` decode with the
defaults, and every request that decoded still decodes. The encoder writes the new keys
(`"entry": null` on each option, `"list": []` and `"map": {}` on a scalar row), and the four
settings scenarios carry them. `status_schema.json` does not change (`StatusJson` reaches none of
these types).
