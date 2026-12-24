kind: additive

`Locale::of_system(lang)`: the language that `LANG` names, English when it is another one or none.

The engine had this rule for `[ui] locale = "auto"` (§23.3, §32.2). `orch` said everything outside the
screen in Korean, and `orch status` without a manager did too, because neither can ask the engine.
All three now use the one rule.

`orch status --json` without a manager gives `modes.locale` by the same rule. It was always `ko`.
The fields and their values are the same as before.

Why additive: one new function. No type, field, key or message changes.
