kind: additive

The DESIGN.md §27.14 extensions that the 0-B type slice (`20261211-contract-types.md`) left out:
the actions `hold_ask_ai{card_id}` (answer `ActionResult.cause_explain`), `card_set_model`,
`goal_set_models{goal_id, override}`, `undo_goal{goal_id}` and `skill_set_excluded`, with their
`action.*.label` keys; the read-only queries `doctor`, `skills` and `autocomplete`; seven
`settings_set` keys (`ui.mouse`, `quota.save_order`, `credits.api_daily_cap_usd`,
`credits.api_use_when`, `skills.auto_scan`, `parser.enabled`, `parser.pins`) with their
`setting.*` keys; `FailureDiagnosis.blocked_dependents`, `recommended_route`, `recommended_reason`,
`premise_report`, `same_gate`; `Blueprint.field_origins`, `eta`, `applied_skills`; and
`PlanPreview.m1_eta`, `total_eta`, `limit_safety`. §27.14 does not say which of its six fields go on
`Blueprint` and which on `PlanPreview`, nor give defaults; this note puts the screen 1 values on
`Blueprint`, the screen 3 values on `PlanPreview`, makes every new field a required key (`Option`
ones nullable, as everywhere else) and says so in §27.14. None of the new actions is always
human-only. `status_schema.json` does not change (`StatusJson` reaches none of these types).
