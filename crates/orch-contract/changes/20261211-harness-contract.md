kind: additive

Engine port step S0b (`c/harness-contract`, crates/orch-engine/PORTING.md §2, S0b). The
adapter contract moves from the Python reference (`src/orch/types.py`,
`src/orch/adapters/base.py`) into `orch-harness`. Nothing that existed changes; `orch-harness`
still does not depend on `orch-contract`.

1. Normalized events (`event`): `Event` with a tagged `EventBody` (`init`, `text`,
   `tool_use`, `tool_result`, `rate_limit`, `api_retry`, `result`, `compaction`, `error`,
   `unknown`; the tag field is `event`), `ErrorKind` (with `upgrade_required`),
   `ErrorSource`, `RateStatus`, `Usage`, `McpServer`, `Problem`. `Event::raw` keeps the
   vendor object and is left out of `==`, as in the reference.
2. Launch types and the trait (`launch`): `Role`, `Credential` (its value never shows in
   `Debug`), `LaunchSpec`, `Launch` (`Debug` shows env names only), `Stdin`,
   `Capability`, `AuthCheckPoint`, `AuthConcurrency`, `Detection`, `LaunchError` and
   `WorkerAdapter`: `build_launch`, `precheck`, `parse_stdout_line`, `parse_stderr`,
   `check_init`, `encode_user_message`, with default `check_home_file` and `login_prompt`.
   The attempt outcome stays out: the engine's `classify` picks an `orch_contract::Outcome`.
3. Shared helpers: `version` (`parse_version`, `version_in_range`, `version_allowed`,
   `is_upgrade_required`, `flags_from_help`, `commands_from_help`) and `paths`
   (`SECRET_HOME_PATHS`, `TOOLCHAIN_HOME_PATHS`, `home_secret_paths`,
   `home_toolchain_paths`, `is_workspace_rule_path`). The reference regexes with lookarounds
   are checked in code (R7). A parity test runs the reference on the same cases; the one
   planned difference is a version part too large for `u64`, which is no version here.
4. The harness registry `HARNESSES` = `claude`, `agy`, `codex`, and `is_harness`. Team B's
   `codex` adapter implements `WorkerAdapter` from this crate.
