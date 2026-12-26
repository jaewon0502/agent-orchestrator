kind: additive

One optional field. Asked for by Team B on #489.

- `RouteSkip.vendor` (§27.3): the company of the skipped route's model, in the roles of
  `OrchestrationView` (the snapshot, the event and the query). The page that picks the models of a
  goal lists every company. One whose routes are all skipped is in no `ModelInfo`, so the page could
  not say which of the reasons is its own. `None` in `PlanningWait` and on the row of a route that
  was switched off, where nothing is grouped by company, and for a route that nothing knows.

A peer of another version does not get it (`trim_for_older`).

Why additive: every message valid before is still valid.
