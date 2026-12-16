kind: additive

`TodoItem.proof`, the bundle a `proof_failed` row is about (`c/todo-proof-ref`, DESIGN.md §27.4,
§27.1). A `proof_failed` row had neither a bundle id nor a milestone, while `proof_rerun` and
`proof_fix_card` take a `bundle_id`; the screen could only tie the two by the order of
`proof_ready` events, so after it connected again `Enter` and `r` had no bundle to send. Team A
proposed putting the bundle on the row on #70 (comment 7764077547) and Team B agreed to this
shape (comment 7770791717).

- `ProofFailedRef { bundle_id, milestone }` and `TodoItem.proof: Option<ProofFailedRef>`. The
  engine fills it only on the current goal's `proof_failed` rows that carry `proof_rerun` or
  `proof_fix_card` (today the `decide_now` ones; an `fyi` note that only opens the proof has none,
  as Team B asked), and raises the row's `version` when the bundle or the milestone changes.
  The screen takes the `bundle_id` of `proof_rerun` and `proof_fix_card` from it, so after a
  reconnect the newest row alone can send one rerun or fix; a past query or a replayed event does
  not restore a bundle.
  On a row without it, the screen keeps both keys blocked unless the same subscription gave a
  valid earlier `proof_ready` for that goal. §27.4 says the same.
- A field added after the contract was fixed writes no key while it is `None` (§27.1, new rule
  '판 고정 뒤 더한 칸'). Every contract type refuses an unknown key, so a peer built before
  this note refuses the row with `"proof": null` as well as with a value. Team B checked this on
  the two `s4_proof_failed` rows with the consumers on main: 6 reads without the key passed, 12
  with `null` or an object failed with `unknown field`. Readers take a missing key and `null` as
  `None`. The engine sends a value only to a peer whose `ux_hello` gave `contract_match: true`;
  a newer screen against an older engine sees rows without it, as above. Every other `None` is
  still written as `null`.
- The attribute scan in `tests/contract_types.rs` refused every `skip_serializing_if`; it now
  lets through exactly `#[serde(default, skip_serializing_if = "Option::is_none")]` on the fields
  of its `ADDED_LATER` list, today `TodoItem.proof`. The list is for fields outside the
  `DisplayText`-free types the scan covers, and each one's sample holds a value.
- Tests: `tests/fields_added_later.rs` reads with a copy of `TodoItem` as it was before this note
  (same keys, unknown keys refused): a row with `proof: None` encodes without the key and the old
  reader takes it, alone, in a `todo_upsert` event and on a snapshot's board; a row with a value
  or with `null` is refused by the old reader; the new reader takes an old row, `null` and a
  value; a ref missing either key, with another key or an unknown milestone is refused. The
  generic round trip covers `ProofFailedRef` and the new default.
- Mock: `s4_proof_failed` sets `snapshot.contract_version` to `"current"`, which `MockEngine`
  resolves to `CONTRACT_VERSION` on load so `hello()` and `snapshot()` match the current contract
  even as later additive notes bump the minor version; its two `proof_failed` rows carry their
  bundle, version 1 `b1` and version 2 `b2` (`M1`). The `fyi` note of `brief_away` (`G3`, only
  `Enter` to the proof) and every scenario whose `contract_version` differs from `CONTRACT_VERSION`
  omit the `proof` key in both `todo_upsert` and `snapshot()`. `orch-mock` checks over every
  scenario that any row carrying `proof` comes from a scenario whose resolved `contract_version`
  matches `CONTRACT_VERSION`, that a `proof_failed` row has a ref exactly when it carries
  `proof_rerun` or `proof_fix_card`, that the ref names a bundle the scenario announces for the
  row's goal and milestone, and that every scripted `proof_rerun` and `proof_fix_card` names the
  ref of a row of the item it answers; the `s4_proof_failed` flow test now checks
  `CONTRACT_VERSION` parity and takes both bundle ids from the rows.

Why additive: a new struct and a new `Option` field with a default, and nothing that decoded
before is refused. Rows without a ref are what every engine sends today, and an older screen
gets no new key unless both sides have this note. No struct literal of `TodoItem` exists outside
`orch-contract`'s own tests on main or on any open branch, so every crate builds as it is.
`status_schema.json` does not change (`TodoItem` is not in `StatusJson`). The frozen Python
reference does not change.

Not here: the engine that fills the ref and leaves it out for an older peer (S5b α23b), and the
screen change that sends from the ref and blocks rows without one, with its tests for a goal, an
item, a version or a bundle that does not match and for the same row sent twice (Team B, b3).
