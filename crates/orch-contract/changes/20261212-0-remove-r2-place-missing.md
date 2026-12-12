kind: breaking

Remove the R2 place to-do item and make `AttemptBrief.failed_tests` worker text (`c/message-keys`).

- `TodoKind::R2PlaceMissing` (`r2_place_missing`) and `MessageKey::TodoR2PlaceMissingTitle`
  (`todo.r2_place_missing.title`) are gone. The 2026-12-09 isolation decision removed R2 and R3
  (DESIGN.md §0), so nothing raises the item; when Docker is down for competition scoring, the
  screen 2 failure menu handles it (§24.1, §25.3). `TodoKind::ALL` has 35 members and
  `status_schema.json` is regenerated (`cargo run -p xtask -- schema`).
- `AttemptBrief.failed_tests` (§27.10) is `Vec<DisplayText>` instead of `Vec<String>`: a test node
  id names a file and a test of the worker's code, so it is `origin = worker` and tainted, like the
  `failed_test` text arg of the diagnosis lines. A bare string no longer decodes.
- Every Mock scenario states `contract_version` "1.0". A 0.x peer sees a different major and opens
  read-only (§27.1 판 번호).
