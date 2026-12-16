kind: additive

`TargetRef.id` takes one spelling per id (`c/contract-ids-limits`, DESIGN.md §27.1, §27.2).

- `ids::parse_canonical_id(text, kind)`: `parse_id` that also refuses any spelling but the one
  `format_id` gives, so `G01`, `C000007` and `R007` are refused and a canonical id has at most
  21 characters. `TargetRef::new`, decoding and encoding use it (they used `parse_id`, which
  reads `G01` as goal 1 as `ids.py` does). `parse_id` is unchanged and keeps serving the padded
  attempt ids of the Mock scenarios.
- `status_schema.json`: `$defs.TargetRef.properties.id` gets the ECMA-262 `pattern` of a
  canonical id of any kind, added by `status_schema()` after generation (the contract takes no
  schemars attribute) and stopping the generation if the place is missing. The pattern bounds
  the digits (20), not the value, and does not tie the letter to `kind`; the decoder still checks
  both. This replaces the "not in the schema" line of `20261211-contract-schema.md` for the id
  format. A Python test (`tests/test_contract_status_schema.py`) runs the committed pattern.

Additive: no type, field, key or enum value changes. What is refused or ignored now are values
no writer emits: managers issue ids with `format_id`, and the 73 Mock scenarios hold 152
`TargetRef` objects and none is padded (padding is only in attempt ids, which are not
`TargetRef`s). The one caller that builds a `TargetRef` from typed text (the client's sentence
parser, not yet on main) now refuses `R01` where it used to pass it on. The same reasoning as
`20261211-contract-strict.md`.
