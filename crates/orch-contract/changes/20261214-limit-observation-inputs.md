kind: additive

`derive_limit_row` and `knowledge_at` stop trusting observations that tell nothing
(`c/contract-ids-limits`, DESIGN.md §27.3).

- `limits`: an observation whose `observed_at`, `resets_at` or `used_frac` is not finite, whose
  `used_frac` is negative, or whose `used_frac * 100` overflows (`f64::MAX / 10` is a finite JSON
  number) is unknown in `knowledge_at` and gives the unknown row of its window in
  `derive_limit_row`, without its non-finite times, so every derived row encodes (before, such a
  row carried an infinite `used_pct` that the encoder refuses). An observation of another account
  counts as none.

Additive: no type, field, key or enum value changes. Before, such an observation gave a row
with an infinite or NaN `used_pct`, `resets_at` or `observed_at` that the encoder refuses, a
negative `used_pct`, or a row that showed another account's usage. No writer emits one: every
quota observation of the 73 Mock scenarios names its own account with finite, non-negative
values, and no engine code on any branch builds observations yet (only the Mock calls
`derive_limit_row`). The same reasoning as `20261211-contract-strict.md`.
