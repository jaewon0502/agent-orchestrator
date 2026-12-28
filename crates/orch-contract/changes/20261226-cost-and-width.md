kind: additive

One optional field and one message key at the end of the list. A proposal of Team A for both teams.

- `OrchestrationView.effective_width: Option<f64>` (§27.3): how many workers the checks, the
  judging and the merges keep up with (§12), from the time a card takes to pass all three and the
  time an attempt takes. The `w` page says with it whether more workers would help. No key when
  there is too little history. No field had this: the screens know neither time.
- `notify.card_cost` (`card_id`): a card has used over ten times the tokens that done cards of its
  size usually take (§12, §11.3). It is only the title of a notification.

A peer of another version gets neither: `trim_for_older` takes the field out of the snapshot, the
`orchestration` event and the answer of the `orchestration` query, and a notification goes to no
screen.

Mock: `home_notices` has the field.

Why additive: every message valid before is still valid.
