kind: additive

0-B contract types (`c/contract-types`): every type of DESIGN.md §27.2 to §27.14 in
`orch-contract`, generated from the design's sketches and checked in (one module per section).

- Structs refuse unknown keys; a nullable field without a default must still be present
  (`json::nullable`); every map field refuses a key given twice; every number field refuses
  NaN and Infinity when encoding.
- Tagged unions (`kind`): `Check`, `OutputBlock`, `UxEventBody`, `ActionParams` (tag = the
  action) and `ActionResult`. Variants without fields are empty struct variants so that they
  too refuse unknown keys.
- `GuardrailCheck.kind` is `guardrail_kind`: `kind` is the `Check` tag (DESIGN.md §27.8 fixed).
- Decode-time rules: an `ActionSpec` has exactly one of `action`, `query`, `copy`; an
  `ActionRequest`'s `params` are those of its `action`.
- Names the design leaves open: `MessageKey` members are derived from the enums whose values
  get a message (to-do titles, action labels, error codes, prepare steps, settings, playbooks,
  proof kinds, one-way why/undo, lesson guards); `ActionResult` tags are `goal`,
  `blueprint_export`, `violations`, `proof_file_path`, `workspace_path`, `suspend_command`,
  `cli_detect`, `promote_guide`; the `GuardrailCheck` tag is `guardrail`; error codes drop the
  identity-code values removed on 2026-12-09.
- Platform traits `DaemonBackend`, `Notifier`, `SecretStore` (§27.11) with `String` errors.
