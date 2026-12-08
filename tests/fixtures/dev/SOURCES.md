# orch-p0 test fixtures: sources

Templates for `tests/test_checks.py` and `tests/test_dev_cli.py`, which drive
the paid P0 checks of `src/orch/dev/checks.py` against `tests/fakes/fake_cli.py`
instead of a real CLI (DESIGN §14 P0, §19.4 item 2). Nothing here was recorded
from a real run, and no file holds a real secret, account name or path.

The test's `launch_transform` fills the placeholders from the built launch, so
the init event matches what the adapter's `check_init` expects:

| Placeholder | Value |
|---|---|
| `{{CWD}}` | `Launch.cwd` |
| `{{MODEL}}` | the `--model` argument |
| `{{MODE}}` | the mode the init check expects: `claude.PERMISSION_MODE` ("default" for every role) or agy `--mode` |
| `{{TOOLS}}` | `Launch.expected_tools` as a JSON list (`[]` when unset) |
| `{{HOME}}` | the test's HOME, to check that recordings replace local paths |
| `{{TOKEN}}` | the launch credential, to check that recordings redact it |

| File | Models | Based on |
|---|---|---|
| `claude_ok.jsonl` | one-turn claude run: init, `rate_limit_event`, text, `result` with `modelUsage` and `structured_output` | `../claude/synthetic_r1_normal.jsonl`, `../claude/synthetic_r0_structured.jsonl` |
| `claude_sigint.jsonl` | claude run that starts `sleep 120` and waits; the test's fake prints a result line on SIGINT | `../claude/synthetic_r1_normal.jsonl` |
| `agy_ok.jsonl` | one-turn agy run: init, one planner step, `result` SUCCESS with `structured_output` | `../agy/synthetic_r0_plan_structured.jsonl` |
| `agy_acp.jsonl` | `agy acp --stdio` JSON-RPC replies to initialize (id 1), session/new (id 2) and session/prompt (id 3), with one session/update notification; printed up front, so each reply is already queued when its request is sent | Agent Client Protocol message names (`initialize`, `session/new`, `session/prompt`, `stopReason`); agy 1.5.24 `acp --help`. Field values are invented |
