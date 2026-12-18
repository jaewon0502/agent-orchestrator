kind: additive

`TodoItem.control_apply`, the plan a `control_apply` row asks to apply (`c/todo-control-apply-ref`,
DESIGN.md §27.4, §27.5, §27.1). `control_apply` takes `plan_hash`, the hash of the plan whose
changes the person reviewed, and the engine refuses with `conflict` when the files no longer give
that plan (S5b α30, #189). The row had no such hash: `DiffView` is for file differences, and the
screen could not tell where a hash came from, so it blocked the action. Team A asked on #189 which
of two shapes to use; Team B chose a ref on the row in the shape of `TodoItem.proof` (comment
7799610977) and Team A agreed (comment 7806722435).

- `ControlApplyRef { plan_hash }` and `TodoItem.control_apply: Option<ControlApplyRef>`. The engine
  fills it only on `control_apply` rows that carry the `control_apply` action, from the same plan
  whose changes the row's `detail` shows, and raises the row's `version` when the plan changes.
  The screen sends `control_apply{plan_hash}` with the row's `item_id` and no target, takes the
  hash from this field only (never from the `detail` text), and keeps `Enter` from sending on a
  row without it. A `conflict` after the human-only confirmation applies nothing; the engine puts
  the row up again with the new changes and their hash, and the person confirms again.
- It is a field added after the contract was fixed (§27.1 '판 고정 뒤 더한 칸'): no key while it is
  `None`, and the engine sends a value only to a peer whose `ux_hello` gave
  `contract_match: true`. `ADDED_LATER` in `tests/contract_types.rs` now lists it beside
  `TodoItem.proof`, and its sample holds a value.
- Tests: `tests/fields_added_later.rs` reads with a copy of `TodoItem` as it was after
  `TodoItem.proof` and before this note: a row with `control_apply: None` encodes without the key
  and the old reader takes it, alone, in a `todo_upsert` event and on a snapshot's board; a row
  with a value or with `null` is refused by the old reader; the new reader takes an old row,
  `null` and a value; a ref without `plan_hash`, with another key or of another type is refused.
  The generic round trip covers `ControlApplyRef` and the new default.
- Mock: `control_apply_review` (current contract version) starts with a row carrying its plan;
  `Enter` sends that plan, the human-only modal follows, the confirmation meets a file changed
  since and gets `conflict`, the row comes back at version 2 with the new changes and a new plan,
  and the second confirmation applies it (`modes.human_reserve_pct` 20 to 30) and removes the row.
  `control_apply_old_engine` (contract version 2.0) has the same row without the key, which the
  screen must not send. `orch-mock` checks over every scenario that a row carries this field only
  if it is a `control_apply` row that offers the action at the current contract version, and
  always then; that the hash is 64 lowercase hex digits and the row shows its changes; that the
  key is never `null`; and that every scripted `control_apply` names a plan a row of that item
  carries. The check that a mismatched contract version omits `proof` now omits this key too.

Why additive: a new struct and a new `Option` field with a default, and nothing that decoded
before is refused. Rows without a ref are what every engine sends today, and an older screen gets
no new key unless both sides have this note. Struct literals of `TodoItem` outside
`orch-contract`'s tests: one in `orch-engine/src/uxview/todo.rs`, which gets `control_apply: None`
here. `status_schema.json` does not change (`TodoItem` is not in `StatusJson`). The frozen Python
reference does not change.

Not here: the engine that fills the ref from the plan it shows and leaves it out for an older
peer (S5b α30, a2), and the screen change that sends from the ref and blocks rows without one
(Team B, b3).
