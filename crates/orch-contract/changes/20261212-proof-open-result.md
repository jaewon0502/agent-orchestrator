kind: additive

The answer side of `proof_open` pinned by a test (`c/zero-b-closeout`, DESIGN.md §33 item 5,
§27.5, §31 I4, I5). Tests only: no type, field, value or wire change; `status_schema.json` does
not change (`xtask schema --check`).

- `ActionResult::ProofFilePath`, the answer of `proof_open` in the §27.5 table, encodes exactly
  `{kind, path}`: `kind` is `proof_file_path` and `path` is a string, with no command, argv or
  text beside it.
- The contract has no table from an action to the result kinds it may answer with
  (`ActionResponse.result` is any `ActionResult`), so that `proof_open` answers only with this
  kind is checked over the Mock scenarios instead (orch-mock `proof_open_paths`): every scripted
  `proof_open` answer names one artifact id and is `done` with `ProofFilePath`, whose path is the
  scenarios' state folder joined with that artifact's `file` (`proofs/<goal_id>/...`, a png or jpg
  screenshot, no `.`, `..` or empty component). No other action answers with a proof file path.
- Not covered: the engine's own checks before it gives a path (the `proof_artifacts` row, a
  regular file that is not a symbolic link, §27.5) are engine work after 0-B.
