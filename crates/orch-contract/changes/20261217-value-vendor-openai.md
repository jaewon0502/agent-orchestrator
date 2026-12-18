kind: additive

`MessageKey::ValueVendorOpenai` (`value.vendor.openai`, no args, no text args) names OpenAI as a
save-order option (§27.10 `quota.save_order`), as `value.vendor.anthropic` and
`value.vendor.google` name theirs. DECISIONS_2026-12-09 §4 item 2 turned on the Codex
subscription route (`codex_chatgpt`), so `openai` can be a vendor with a connected subscription
route, and the save order offers every such vendor once by its own key. Until now the engine had
no key to label it with and left it out of the options.

Nothing else on the wire changes. An API key alone does not make `openai` an option: API keys are
never in the save order and are always spent last (U17, §30 X17).

The Mock scenario `settings_codex_subscription` shows the option: `settings_default` with a Codex
CLI connected by its subscription and its route in the build and verify roles, so `openai` is
offered once after `anthropic` and `google` and the pins offer the route in those two roles.
The Korean and English wording of the key is Team B's (b3 locales), on this same branch.
