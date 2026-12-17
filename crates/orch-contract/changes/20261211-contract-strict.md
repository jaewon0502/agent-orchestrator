kind: additive

The decoder, the reducer and the status schema refuse inputs that do not fit the contract
(follow-ups of the pre-merge review of the 0-B slices). Most of it is what DESIGN already said;
the `Scalar` float bound is a new narrowing of §27.2's `float`. The note is additive because the
contract is still being fixed in 0-B (CONTRIBUTING: the additive/breaking split applies once 0-B
has fixed it; every note so far is additive) and no writer emits a refused value: the Rust engine
builds no events yet, the Python reference has no `Scalar`, and every number DESIGN puts in a
`Scalar` is far below 2^63.

- `Scalar` (DESIGN.md §27.2): an integer must fit `i64`, and, new, a float must be finite with
  |v| < 2^63, both ways. serde_json reads an integer literal past `u64::MAX` or below `i64::MIN`
  as a float, so `18446744073709551616` and `-9223372036854775809` used to become a `Float`
  quietly while `9223372036854775808` was refused; they, and any float at or past 2^63 such as
  `1e19` (accepted before), are now refused, and the encoder refuses to write such a `Float`.
  The workspace turns on serde_json's `float_roundtrip` (no new crate, `Cargo.lock` unchanged):
  without it the parser is not correctly rounded, so about one float in ten did not come back
  exactly, in every `f64` field of the contract.
- `reduce` (§27.6): a signal must name a goal the snapshot has (`receipt`, `merged`, `landing`,
  `undo`, `proof_ready`, `arena_started`, `arena_decided`); §27.1 bounds only the snapshot's
  cards and no event removes a goal. It must also name a card the snapshot has for
  `premise_review_started` and `arena_started`, which are sent while the card is unfinished. Not
  checked, because the engine may send them after the row left the snapshot or before it
  arrives: `merged.card_id`, `arena_decided.card_id` (an `arena_pick` after the merge),
  `receipt.affected_cards`, `arena_decided.graft_card_id`, `proof_ready.card_id` and attempt ids.
- `status_schema.json` (§27.1): every integer (all are `i64`) gains `minimum` and `maximum`, so
  `9223372036854775808` fails the schema as it fails the decoder. Not in the schema, recorded as
  a known difference: JSON Schema 2020-12 counts a number with a zero fraction as an integer and
  no keyword tells `1.0` from `1`, so the schema takes `1.0`, `1e2` and `-0` for an integer while
  the decoder refuses them. A validator that reads every number as an `f64` cannot place values
  within about 1024 of ±2^63; one that keeps integers exact applies the range exactly.
