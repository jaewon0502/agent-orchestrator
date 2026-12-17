kind: additive

`orch status --json` JSON Schema (`c/contract-schema`, DESIGN.md §27.1 "스키마 고정", §27.4).

- `crates/orch-contract/status_schema.json`: JSON Schema 2020-12 of `StatusJson`, made by
  `cargo run -p xtask -- schema` from the Rust types and committed. `cargo test` (xtask) fails
  when the committed file differs; `cargo run -p xtask -- schema --check` says the same.
- orch-contract gains the optional feature `schema` (schemars 1, default features off apart from
  `derive` and `std`); only xtask turns it on. It adds `orch_contract::status_schema()` and a
  `JsonSchema` derive on the types `StatusJson` reaches. Without the feature nothing changes.
- Every key of every object is required, `null` included where the type is nullable, and no
  other key is allowed: the decoder's rules (§27.1). Enum values are the Rust values.
- Not in the schema: the id format inside `TargetRef.id` (the decoder checks it with
  `ids::parse_id`) and non-finite numbers (JSON has none).
