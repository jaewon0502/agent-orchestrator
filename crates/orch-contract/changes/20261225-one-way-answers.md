kind: additive

What a person needs to answer for a hard-to-undo change (§25.5 U57). A proposal of Team A after
Team B's review of PR 449. Two optional fields and one message key, no new type.

- `OneWayFlag.paths_left_out: Option<i64>` (§27.3): how many files of the change `paths` does not
  name. The engine cut the list at 20 without a word. `OneWayFlag::PATHS_MAX` is that number.
- `Briefing.one_way_left_out: Option<i64>` (§27.10): the same for the changes of one briefing, which
  end at `OneWayFlag::LIST_MAX`.
- `one_way.held`: the diagnosis of a change that a person put aside. It was `one_way.waiting`, which
  says that the merge waits for an approval.

`None` writes no key. A peer of another version gets neither field, and `one_way.waiting` for the new
key (`trim_for_older`).

`TodoItem.one_way` is now filled on the `unhold` row of such a change as well (§27.4), so the reason,
the files and the way back are still there when the person decides again.

A confirmation of `one_way_approve` counts for the attempt that the card had when the question was
asked, and for the flags it had then. With another attempt or other flags by then it is `stale`, as
for a changed repository. No type changes.

A `one_way_review` row can have an empty `one_way`: the stored flags are of another version and
cannot be read. The change waits, `one_way_approve` is `stale`, and `one_way_hold` works.
