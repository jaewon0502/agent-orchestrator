kind: additive

`RawLogPage.page` counts from 0, and `0 <= page < pages` (`c/raw-log-page-base`, DESIGN.md
§27.10). §27.10 gave `RawLogPage` a page number and a page count but no base, so a screen could
not tell whether `pages` named the last page or one past it; the TUI's raw-log guard
(`crates/orch-tui/src/link/peek.rs`) accepts `0..=raw_pages` for that reason. Team A proposed
base 0 and Team B agreed.

- §27.10 and the doc comments on `RawLogPage.page`, `RawLogPage.pages` and `PeekView.raw_pages`
  state the rule: `page` counts from 0, `0 <= page < pages`, and `pages` is the attempt's
  `PeekView.raw_pages` when the engine answers. A running attempt's log grows, so `pages` can
  exceed the `raw_pages` of a view the screen took earlier, and a page below that count stays
  valid. The `raw_log{attempt_id, page}` query (§27.5) asks for
  a page by that number, as the Mock test and the TUI's reply check (`log.page == page`) already
  assume.
- The contract sample `RawLogPage` has `page` 0 of `pages` 1; its `page` 1 was one past the end
  under this rule.
- Not here: the screen's range and boundary tests, which Team B moves to `0..pages` in its own
  change (the guard is b3), and what an engine answers for a page out of range.

Why additive: no type, field, key or enum value changes, and nothing that decoded before is
refused (the decoder does not check the range). §27.10 had no base, so this sets one where there
was none, as `20261214-banner-expiry.md` did for `expires_at`. The one scenario that answers
`raw_log` (`peek_testing`: page 2 of 3, `raw_pages` 3) and its orch-mock test
(`(0..page.pages).contains(&page.page)` and `page.pages == peek.raw_pages`) already count from 0.
A breaking note would make the contract 2.0, open the screens read-only against an engine one
note behind (§27.1) and fail the same-major check of the 73 scenarios' `contract_version` "1.0",
for no wire change. The frozen Python reference has no `raw_log` query. `status_schema.json` does
not change (`StatusJson` has no Peek types).
