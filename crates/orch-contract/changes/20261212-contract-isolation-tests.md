kind: additive

The §31 I4 `DisplayText` isolation test made structural, and the isolation scope note checked
(`c/contract-isolation-tests`, DESIGN.md §33). Tests, doc comments and `JsonSchema` impls under
the `schema` feature only: no type, field, value or wire change; `status_schema.json` does not
change (`xtask schema --check`).

- The `tainted` scan of `ActionSpec`, `CommandSpec`, `TargetRef` and `StatusJson` saw a field's
  type only through its sample's value, and `None`, `[]` and `{}` encode the same whatever they
  would hold: a new nullable `DisplayText` field with a `None` sample passed every test. A new
  test fails on any `null`, `[]` or `{}` in those samples and in the sub-samples inside them
  (`ParamSpec`, `ChoiceOption`, `EnvVar`, `EngineHealth`, `LimitRow`, `GoalStatus`, `TodoBrief`,
  ...). `ActionSpec` is scanned in all three shapes; each may leave only its two unused targets
  `null`. The samples already filled every field, so none changed. The same test refuses a serde
  attribute anywhere in the contract that skips a field when encoding (`skip`,
  `skip_serializing`, `skip_serializing_if`), flattens one (a flattened `None` writes no key) or
  encodes one through another type (`with`, `into`: schemars would take that type's schema), and
  any schemars attribute, so every field is on the wire to be scanned and its type is seen
  by the compile-time check below. String values in an attribute (`rename = "skip"`) and
  attributes quoted in comments are not read.
- The compile-time check now covers all four types. Every type `ActionSpec`, `CommandSpec` and
  `TargetRef` reach derives `JsonSchema` under the `schema` feature, as the types `StatusJson`
  reaches already did: `ActionSpec`, its wire form, `ParamSpec`, `ChoiceOption`, `CommandSpec`,
  `EnvVar`, `PlainMessageRef`, `MessageKey` and `ActionKind`; `Scalar` gets a hand-written impl
  (string, number, boolean or null). `DisplayText` has none, so a `DisplayText` anywhere inside
  the four types does not compile with the feature on, which every workspace build has through
  xtask. That includes an enum variant no sample picks, such as a new `Option<ActionResult>`
  field whose sample is a `goal` result: `suspend_command` holds a `MessageRef`. A test needs the
  four impls, and another fails if `DisplayText` gets one.
- A test fails if the contract's sources or `status_schema.json` name `IsolationMode`,
  `IdentityChallenge`, `identity_confirm` or `sandbox`, in any case and with any separators
  within one name (`identity.confirm`, `--sandbox`, `sandbox_backend`), comments included (the
  2026-12-09 isolation decision removed them). Separate words do not run together: `tabs and
  boxes` passes. The Mock scenarios are not scanned here.
- Not covered: a hand-written `JsonSchema` impl on a type that holds a `DisplayText` would get
  past the compile-time check, and a build of orch-contract alone (`cargo test -p
  orch-contract`) leaves the `schema` feature and that check off.
