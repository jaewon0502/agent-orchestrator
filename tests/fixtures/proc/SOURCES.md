# tests/fixtures/proc

Input for `tests/fakes/fake_cli.py` (`FAKE_FIXTURE`), used by `tests/test_proc.py`.

These files do not model any vendor format and are not recordings. They use a
small neutral JSON-lines format that only the inline test adapter in
`tests/test_proc.py` understands (`init`, `text`, `tool_use`, `tool_result`,
`result`; anything else becomes `Unknown`). They exercise process control
(DESIGN §7.2, §7.3, §14 P0), not CLI parsing.

| File | Purpose |
| --- | --- |
| `basic.jsonl` | one normal turn: init, text, one tool call, result |
| `tools.jsonl` | five tool calls, for the manager's tool-call cap |
| `bad_init.jsonl` | init that reports a tool outside the allowed set (`Bash`) |
| `no_init.jsonl` | output whose init line the adapter does not recognise (format drift) |
