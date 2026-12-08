# claude fixtures: sources

Fixtures for `src/orch/adapters/claude.py` (DESIGN §1.6, §1.7, §4.4, §7.2, §16.8).

Only the `recorded_help_*.txt` files are real captures. Every `synthetic_*` file
models the stream-json format from documentation, without a real recording.
The paid P0 run (`--confirm-paid-tests`, §14) must record real runs and replace
them. Field names and values that are guesses are marked `P0-CONFIRM` in
`claude.py`.

No fixture holds a secret, a token, an account name or a real session ID. All
IDs are `00000000-0000-4000-8000-...` placeholders, paths are under `/orch-test`.

Real runs recorded by the paid checks (`orch-p0 checks run --kind paid
--confirm-paid-tests --record-fixtures`) go to
`tests/fixtures/recorded/claude/<check-id>.jsonl` with `.stderr.txt` and
`.meta.json`, not to this directory. They are redacted with `orch.redact`, local
paths become `/orch-p0/...`, and session, message, request and tool-call IDs
become stable placeholders such as `<session-1>` (the same ID gets the same
placeholder in all three files; owner decision 2026-12-06). A recording that still
holds a finding is not written. Paid checks also run on a CLI version orch followed
after its free checks (DESIGN §4.7), so a recording can come from a version
outside the adapter's `tested_versions`; `cli_version` in `.meta.json` names it.

## Reference material (read-only, local copies of the Claude Code docs)

- `agent-sdk_typescript.md`: Agent SDK TypeScript reference, message types.
- `headless.md`: "Handle API retries" (`system/api_retry` fields), "Read session metadata".
- `errors.md`: message texts ("Usage limits", "Authentication errors", "Server errors").
- `env-vars.md`: `CLAUDE_CODE_STARTUP_FAILURE_RESULTS`.

## Recorded

| File | What |
|---|---|
| `recorded_help_2.1.336.txt` | `claude --version` and `claude --help` of 2.1.336, captured 2026-12-05 (the same capture as `tests/fakes_detect/synthetic_claude`, full option list). Used to test that every flag the adapter emits is in `required_flags` and printed by `--help`. |
| `recorded_help_2.1.337.txt` | `claude --version` and `claude --help` of 2.1.337, captured 2026-12-05 after an auto-update. Same option list as 2.1.336; only the new `accept-program` subcommand differs. |

## Synthetic

Common shapes: `system/init` from SDK `SDKSystemMessage`; `assistant` from
`SDKAssistantMessage` (`message` is an API `BetaMessage`, `error` is
`SDKAssistantMessageError`); tool results from `SDKUserMessage`; `result` from
`SDKResultMessage` with `ModelUsage` rows; `rate_limit_event` from
`SDKRateLimitEvent`. Init values: `claude_code_version` "2.1.336", `apiKeySource`
"none" (SDK `ApiKeySource`: no API key, i.e. the setup-token route), model
"claude-opus-5-5", `permissionMode` "default" for every role: under orch's
`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` every init of the first paid run (2.1.337,
`../recorded/claude-2.1.337/`) said "default" (`claude.PERMISSION_MODE`).

| File | Models | Based on |
|---|---|---|
| `synthetic_r1_normal.jsonl` | R1 run: thinking, text, Bash and Edit tool calls, an `allowed` rate event, `result` success with two `modelUsage` rows (main model plus a helper model) | SDK `SDKSystemMessage`, `SDKAssistantMessage`, `SDKUserMessage`, `SDKResultMessage` ("`modelUsage`: per-model totals for every model call ... including ... internal calls"), `ModelUsage` |
| `synthetic_rate_limit_rejected.jsonl` | plan window used up: `rejected` with `resetsAt` (epoch seconds) and `utilization` 1.0, then an assistant `error: rate_limit` with the session-limit text and an error result | SDK `SDKRateLimitEvent`; `SDKAssistantMessage` ("A 429 against your quota is `'rate_limit'`"); errors.md "You've hit your session limit"; `rateLimitType` is not in the SDK type (P0-CONFIRM) |
| `synthetic_rate_limit_warning_overage.jsonl` | `allowed_warning` at 0.85 with `overageEnabled` true and `isUsingOverage` false, run continues | SDK `SDKRateLimitEvent` ("On a warning about a plan usage limit ... `overageEnabled` reports whether the account has usage credits turned on"); `isUsingOverage`, `rateLimitType` are guesses (P0-CONFIRM) |
| `synthetic_api_retry_529.jsonl` | two `system/api_retry` events with `error_status` 529 and `error` "overloaded", then success | headless.md "Handle API retries" field table; SDK `SDKAssistantMessageError` ("`'overloaded'`: appears on `api_retry` events when the API returns a 529") |
| `synthetic_billing_error.jsonl` | assistant `error: billing_error` with "Credit balance is too low", error result | SDK `SDKAssistantMessageError`; errors.md "Credit balance is too low" |
| `synthetic_credits_required.jsonl` | `rejected` with `errorCode: credits_required`, `canUserPurchaseCredits`, `hasChargeableSavedPaymentMethod`, then the weekly-limit text | SDK `SDKRateLimitEvent` ("When `errorCode` is `"credits_required"`, the rejection is from a claude.ai subscription whose included usage is exhausted"); errors.md "You've hit your session limit" (weekly form). The assistant text that follows in `-p` is a guess |
| `synthetic_auth_failed.jsonl` | assistant `error: authentication_failed`, error result with `api_error_status` 401 | SDK `SDKAssistantMessageError`; errors.md table row "`Failed to authenticate: OAuth token revoked`" |
| `synthetic_wrong_auth_path.jsonl` | init with `apiKeySource` "ANTHROPIC_API_KEY" on a subscription launch; the run itself succeeds | SDK `ApiKeySource`; authentication.md "Authentication precedence" (`ANTHROPIC_API_KEY` outranks `CLAUDE_CODE_OAUTH_TOKEN`) |
| `synthetic_disallowed_mcp.jsonl` | R1 init that lists an MCP server `github` (with `source`) and its tool | SDK `SDKSystemMessage` `mcp_servers[{name, status, source}]`; MCP tool naming `mcp__<server>__<tool>` |
| `synthetic_commander_init_ok.jsonl` | commander init with exactly `mcp__orch__*` tools, `orch` connected; a replayed user message (`isReplay`), one orch tool call, result with `user_message_uuid` | SDK `SDKSystemMessage`, `SDKUserMessageReplay`, `SDKResultMessage` (`user_message_uuid`); DESIGN §16.8 tool lock |
| `synthetic_commander_init_bash.jsonl` | the same commander init but `Bash` is still in `tools` | DESIGN §14 P0 commander lock check |
| `synthetic_compaction.jsonl` | `system/compact_boundary` with `trigger` "auto" and `pre_tokens` | SDK `SDKCompactBoundaryMessage` |
| `synthetic_r0_structured.jsonl` | R0 with `--json-schema`: a `StructuredOutput` tool call and `structured_output` on the result | SDK `SDKResultMessage` (`structured_output`); the `StructuredOutput` tool name in init is a guess (P0-CONFIRM) |
| `synthetic_startup_sandbox_unavailable.jsonl` | refused start: `error_during_execution` result with `startup_failure_reason` "sandbox_required_unavailable" and zeroed totals | SDK "`startup_failure_reason`" (value table, "A start that Claude Code refuses because `failIfUnavailable` is on and the sandbox can't start"); env-vars.md `CLAUDE_CODE_STARTUP_FAILURE_RESULTS`. The `errors` text is a guess |

Stderr lines used in `tests/test_adapter_claude.py` are quoted from errors.md
(sections named next to each case).
