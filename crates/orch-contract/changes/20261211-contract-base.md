kind: additive

0-B contract base (`c/contract-base`). `orch-contract` gets its first types and serde and
serde_json as dependencies:

- the shared enums of DESIGN.md §27.1: `CardState` (+ `waiting_env`), `CardKind`, `HoldKind`
  (+ `human_undo`, `one_way`), `VerdictValue`, `Diversity`, `Outcome` (+ `negative_result`),
  `Level` and `ids::Kind` (+ D, F, B, K, N), with the reference implementation's values;
- §27.2 `TextOrigin`, `DisplayText` (decoding refuses untainted model, worker or external
  text), `TargetRef` (decoding refuses an id that is not a whole id of its kind) and `Scalar`;
- `json::strict_map` (a map key given twice is an error) and `json::finite` (encoding a
  non-finite number is an error instead of `null`).

`ids::parse_id` accepts ASCII digits only; the Python `\d` also took other Unicode digits.
`CONTRACT_VERSION` is now derived from these notes by `build.rs`. `MessageRef`,
`PlainMessageRef` and `MessageKey` wait for the list of message keys.
