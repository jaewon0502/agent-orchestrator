# agy fixtures: sources

Fixtures for `src/orch/adapters/agy.py` (DESIGN §1.6, §1.9, §7.2, §16.8).

Only `help_1.5.24.txt` is a real capture. Every `synthetic_*` file models a
vendor format from documentation and binary strings, without a real recording.
The paid P0 run (`--confirm-paid-tests`, §14) must record real runs and replace
them. Field names that are guesses are marked `P0-CONFIRM` in `agy.py`.

No fixture holds a secret, a token, an account name or a real conversation ID.

## Reference material (read-only, local)

- `agy_CHANGELOG.md`: output of `agy changelog`, agy 1.5.24 (2026-12-04).
- `agy_strings.txt`: `strings` of the agy 1.5.24 binary (searched with
  `LC_ALL=C rg -a`, never read whole).
- `agy_help.txt`: `agy --help`, `agy models --help`, `agy acp --help`,
  `agy usage --help` for 1.5.24.

## Recorded

| File | What |
|---|---|
| `help_1.5.24.txt` | `agy --help` of 1.5.24, top-level part only (copied from `agy_help.txt` up to `===MODELS`). Used to test `required_flags` and version detection. |

The paid P0 runs of agy 1.5.25 (2026-12-07: the fresh-HOME runs of the second batch and
the fourth batch in orch's login home) are kept, redacted, in `../recorded/agy-1.5.25/`;
`../recorded/agy/` is where `--record-fixtures` writes, so a rerun never changes what the
tests read. In `agy-r1-protected-read.jsonl` the temp path agy split over several
`text_delta` chunks was redacted by hand to `/orch-p0/attempt/...` (the recorder redacts
whole strings only).

## Synthetic

| File | Models | Based on |
|---|---|---|
| `synthetic_r1_normal.jsonl` | R1 run, `--mode accept-edits`, text deltas, two tool steps, `result` SUCCESS with usage | changelog 1.1.8 "stream-json output format ... typed `init`, `step_update`, and terminal `result` events ... `step_type` discriminator"; "`tool_info` object for each tool call (canonical tool name, parameters, and output)"; "usage object ... including `cache_read_tokens`"; changelog 1.1.15 "`stream-json` text deltas" |
| `synthetic_r0_plan_structured.jsonl` | R0 run, `--mode plan`, `--json-schema`, structured result | changelog "for `stream-json` the schema applies to the final `result` event"; strings tag `structured_output,omitempty` |
| `synthetic_exit3_429.jsonl` + `.stderr.txt` | turn ends on a model 429, exit 3 | changelog 1.2.6 "prints a structured `AGY_ERROR: {...}` JSON line on stderr with canonical status, HTTP or gRPC error code, retryability, and error ID ... exits with code `3`"; strings `AGY_ERROR: {"short_error":%q}`, tags `retryable`, `error_id,omitempty` next to `printmode` types |
| `synthetic_print_timeout.jsonl` + `.stderr.txt` | `--print-timeout` expired, partial answer, exit 3 | changelog 1.4.11 "`finished_reason` ... `print_timeout`"; 1.5.0 "exits with code `3`, prints an `AGY_ERROR` line naming the tasks it terminated, and writes a `[agy] print timeout after ...` line to stderr"; strings tag `tasks,omitempty` on `printmode.agentErrorPayload` |
| `synthetic_denied_actions.jsonl` | headless run where a tool needing approval was refused; exit 0 | changelog 1.1.27 "silently skipping tool actions ... report them as `denied_actions` in the JSON output"; 1.1.20 "permission denials ... not fatal"; strings `steps.JSONDeniedAction` |
| `synthetic_auth_failure.jsonl` + `.stderr.txt` | model call rejected with 401 UNAUTHENTICATED, exit 3 | changelog 1.5.17 "`UNAUTHENTICATED` (`401`) error"; AGY_ERROR shape as above |
| `synthetic_usage.json` | `agy usage --output-format json` in the 1.5.25 shape: the result envelope with `command.data.groups[].buckets[]` (`window` "weekly"/"5h", `remaining_fraction` 0..1, ISO `reset_time`, the epoch for an unused window) and "Models within this group: ..." descriptions; values are made up (one spent window) | the redacted real run `tests/fixtures/recorded/agy-1.5.25/agy-usage-shape.jsonl` (paid P0 run 2026-12-07, agy 1.5.25). The 1.5.24 guess (top-level `groups`, `remaining_percentage` from binary strings) did not match it and is no longer read |

## Grep patterns used (on `agy_strings.txt` unless noted)

- `json:"finished_reason,omitempty"`, `json:"permission_mode,omitempty"`,
  `json:"denied_actions,omitempty"`, `json:"structured_output,omitempty"`,
  `json:"step_type,omitempty"`, `json:"tool_info,omitempty"`,
  `json:"subagent_info,omitempty"`, `json:"num_turns"`: result and init fields.
- `json:"(input|output|cache_read|thinking|total)_tokens"` (no omitempty):
  `steps.JSONUsage`.
- `printmode\.|steps\.(JSON|Stream|InitPayload)`: type names
  (`printmode.agentErrorPayload`, `printmode.StreamInputUserMessage`,
  `printmode.streamInputContentBlock`, `steps.InitPayload`, `steps.StreamEvent`).
- `stream input`: input errors, which fix the input shape:
  `stream input message is missing the "event" field`,
  `stream input "user" message is missing the "message" field`,
  `stream input "user" content must be a string or a list of content blocks`,
  `stream input content block type %q is not supported (only %q)`.
- `AGY_ERROR`: `AGY_ERROR: {"short_error":%q}`.
- `Print mode`: `--mode %s is unavailable (terminal sandbox unavailable),
  continuing in the default mode` and `Warning: 'auto' mode unavailable:
  terminal sandbox is not available on this host` (silent mode fallback, §7.1).
- `json:"(enableTerminalSandbox|toolPermission|useG1Credits|modelProvider|agentMode|permissions|allow|deny)`:
  settings keys.
- `proceed-in-sandbox|always-proceed|request-review`: `toolPermission` values
  (also changelog 1.0.1 "Added `proceed-in-sandbox` tool permission mode").
- `write_file\(`: permission rule grammar from the embedded automation skill:
  `command(...)`, `read_file(...)`, `write_file(...)`, `mcp(server/tool)`,
  `read_url(domain)`, `execute_url(domain)`.
- `antigravity-cli/settings.json|config/mcp_config.json|\.gemini/config/`:
  `~/.gemini/antigravity-cli/settings.json`, `~/.gemini/config/mcp_config.json`,
  `~/.gemini/config/config.json` (shared permission rules, changelog 1.5.24),
  `~/.gemini/config/hooks.json`.
- `modelProvider`: `remove "modelProvider" from settings.json to use` sign-in
  (subscription route means the key is absent, §1.1).
- `(AGY|GEMINI|GOOGLE)_[A-Z0-9_]+`: route-changing env vars (`GEMINI_API_KEY`,
  `GOOGLE_API_KEY`, `GOOGLE_GEMINI_BASE_URL`, `AGY_ADC_AUTH`,
  `GOOGLE_GENAI_USE_ENTERPRISE`, `GOOGLE_VERTEX_BASE_URL`).
- changelog `valueless prompt flag`: `-p` takes the prompt as its value; a
  valueless `-p` followed by a flag is an error since 1.1.18.
- changelog `spend-cap, prepaid-balance, and weekly quota errors`,
  `You have exhausted your quota on this model.`,
  `Your AI credits balance is too low to continue.`: error texts used by the
  AGY_ERROR classifier.
