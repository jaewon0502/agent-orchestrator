//! Problem codes emitted by the adapters, detection and process control (port of the v4
//! reference `orch/problem_codes.py`).
//!
//! A problem refuses a launch or stops a run (§4.7, §5, §7.2). Callers match on these
//! constants, never on the detail text. The values are stable strings that end up in logs
//! and the attempt record, so they are the reference's, byte for byte
//! (`tests/problem_codes_parity.rs`).
//!
//! The groups at the bottom say where a code comes from:
//!
//! - [`PRECHECK`]: `adapter.precheck` refused the launch, nothing was spawned.
//! - [`INIT_CHECK`]: `adapter.check_init` found the init event differs from the launch;
//!   the run is stopped at once (§7.2).
//! - [`PROC`]: the process layer could not start the run or saw drift around it.
//! - [`DETECT`]: binary detection refuses the binary (§4.7).
//! - [`HARNESS_DRIFT`]: codes that classify the attempt as `harness_drift` (§5: expected
//!   event missing, flag rejected, settings mismatch).

// -------------------- argv (precheck)
// Flags the manager never passes, or must always pass (§7.2, §16.8).

/// claude --bare skips the setup-token (§1.18)
pub const FLAG_BARE: &str = "flag_bare";
/// resume or fork an old session; each attempt starts fresh
pub const FLAG_RESUME: &str = "flag_resume";
pub const FLAG_BYPASS_PERMISSIONS: &str = "flag_bypass_permissions";
/// agy: resume, bypass, remote, extra workspace dirs
pub const FORBIDDEN_FLAG: &str = "forbidden_flag";
/// claude without -p/--print
pub const FLAG_PRINT_MISSING: &str = "flag_print_missing";
pub const FLAG_STRICT_MCP_MISSING: &str = "flag_strict_mcp_missing";
/// claude R0 and commander lock (§7.2, §16.8)
pub const FLAG_RESTRICTED_MISSING: &str = "flag_restricted_missing";
/// a required flag with a value is absent
pub const FLAG_MISSING: &str = "flag_missing";
/// agy positional argument
pub const UNEXPECTED_ARGUMENT: &str = "unexpected_argument";
/// agy would read it as a flag
pub const PROMPT_STARTS_WITH_DASH: &str = "prompt_starts_with_dash";
/// agy: neither -p nor --input-format stream-json
pub const NO_INPUT: &str = "no_input";
/// stream-json input without a stdin pipe
pub const STDIN_NOT_PIPE: &str = "stdin_not_pipe";
/// not stream-json
pub const OUTPUT_FORMAT: &str = "output_format";
/// agy -p defaults to auto since 1.5.7 (§7.2)
pub const MISSING_MODE: &str = "missing_mode";
/// agy auto mode before P0 measures it (§7.2)
pub const MODE_NOT_ALLOWED: &str = "mode_not_allowed";
/// model always explicit (§7.2)
pub const MISSING_MODEL: &str = "missing_model";
/// agy worker without --sandbox (§7.1)
pub const SANDBOX_MISSING: &str = "sandbox_missing";
/// configured permission mode is not the role's mode
pub const ROLE_MODE_MISMATCH: &str = "role_mode_mismatch";
/// claude allow rule beyond the role's lock (§7.2 scrub)
pub const ROLE_ALLOW_RULE: &str = "role_allow_rule";
/// claude commander needs --tools "" (§16.8)
pub const COMMANDER_BUILTIN_TOOLS: &str = "commander_builtin_tools";
/// claude R0 tools beyond Read/Glob/Grep (§7.1)
pub const R0_TOOLS_NOT_READ_ONLY: &str = "r0_tools_not_read_only";

// -------------------- credentials and env (precheck)
// One credential per launch, no route switches, no auto-update (§4.7, §6.3, §7.2).

pub const MULTIPLE_CREDENTIALS: &str = "multiple_credentials";
pub const NO_CREDENTIAL: &str = "no_credential";
/// moves the CLI to another route or provider
pub const ENV_FORBIDDEN_KEY: &str = "env_forbidden_key";
/// agy: any GEMINI_/GOOGLE_/AGY_/... key
pub const VENDOR_ENV: &str = "vendor_env";
/// the manager waits for resets itself
pub const ENV_RETRY_WATCHDOG: &str = "env_retry_watchdog";
/// claude CLAUDE_CODE_SUBPROCESS_ENV_SCRUB != 1
pub const ENV_SCRUB_OFF: &str = "env_scrub_off";
/// claude CLAUDE.md or auto memory not turned off (DN-06)
pub const ENV_INSTRUCTIONS_ON: &str = "env_instructions_on";
pub const AUTOUPDATER_ENABLED: &str = "autoupdater_enabled";
pub const HOME_MISSING: &str = "home_missing";
/// claude CLAUDE_CONFIG_DIR
pub const CONFIG_DIR_MISSING: &str = "config_dir_missing";
pub const CONFIG_DIR_INSIDE_WORKDIR: &str = "config_dir_inside_workdir";

// -------------------- launch files and settings (precheck)
// Files the manager writes, and the settings inside them (§6.3, §7.2, §12, §19.2).

/// the worker could edit it
pub const FILE_INSIDE_WORKDIR: &str = "file_inside_workdir";
/// a flag names a file the launch does not write
pub const FILE_NOT_MANAGED: &str = "file_not_managed";
pub const SETTINGS_NOT_WRITTEN: &str = "settings_not_written";
pub const SETTINGS_INVALID: &str = "settings_invalid";
pub const SETTINGS_API_KEY_HELPER: &str = "settings_api_key_helper";
pub const SETTINGS_ENV_BLOCK: &str = "settings_env_block";
pub const SETTINGS_FORBIDDEN_KEY: &str = "settings_forbidden_key";
pub const SETTINGS_BYPASS_MODE: &str = "settings_bypass_mode";
/// claude Bash without failIfUnavailable sandbox
pub const SANDBOX_NOT_ENFORCED: &str = "sandbox_not_enforced";
/// agy enableTerminalSandbox not true
pub const TERMINAL_SANDBOX_OFF: &str = "terminal_sandbox_off";
/// agy R1 toolPermission not proceed-in-sandbox
pub const TOOL_PERMISSION: &str = "tool_permission";
pub const TOOL_PERMISSION_ALWAYS_PROCEED: &str = "tool_permission_always_proceed";
pub const PERMISSIONS_ALLOW_NOT_EMPTY: &str = "permissions_allow_not_empty";
/// agy R0/commander deny rules (§7.1, §16.8)
pub const LOCKDOWN_DENY_MISSING: &str = "lockdown_deny_missing";
/// A claude R1 launch lacks an Edit deny rule of its `Launch.write_deny` globs (DN-33).
pub const WRITE_DENY_MISSING: &str = "write_deny_missing";
/// agy modelProvider moves off the subscription (§1.1)
pub const MODEL_PROVIDER_SET: &str = "model_provider_set";
/// useG1Credits on while policy is off (§19.2)
pub const G1_CREDITS_ENABLED: &str = "g1_credits_enabled";
pub const G1_CREDITS_NOT_EXPLICIT: &str = "g1_credits_not_explicit";
pub const MCP_CONFIG_INVALID: &str = "mcp_config_invalid";
pub const MCP_CONFIG_MISMATCH: &str = "mcp_config_mismatch";
/// A workspace rule file at the top of the workdir that the CLI would put into the model
/// (agy AGENTS.md, GEMINI.md, .agents/; §7.2, §9.3). orch hides them from its workdirs.
pub const WORKSPACE_RULES_PRESENT: &str = "workspace_rules_present";

// -------------------- init event (check_init)
// The init event must match the launch, else harness_drift (§7.2, §14 P0).

pub const TOOLS_MISMATCH: &str = "tools_mismatch";
/// §14 P0 commander lock, §16.8
pub const COMMANDER_FORBIDDEN_TOOL: &str = "commander_forbidden_tool";
pub const MCP_NOT_ALLOWED: &str = "mcp_not_allowed";
pub const MCP_NOT_CONNECTED: &str = "mcp_not_connected";
/// wrong auth route (§6.3)
pub const AUTH_SOURCE_MISMATCH: &str = "auth_source_mismatch";
/// e.g. an ignored --settings file
pub const PERMISSION_MODE_MISMATCH: &str = "permission_mode_mismatch";
pub const INIT_PERMISSION_MODE_MISSING: &str = "init_permission_mode_missing";
pub const MODEL_MISMATCH: &str = "model_mismatch";
/// The CLI reports no sandbox for a launch that runs commands (§7.1): agy for a writing
/// role, claude (init `sandbox_enabled` false) for one with Bash.
pub const SANDBOX_UNAVAILABLE: &str = "sandbox_unavailable";
pub const CWD_MISMATCH: &str = "cwd_mismatch";
pub const CLI_VERSION_MISSING: &str = "cli_version_missing";
/// §4.7 tested range
pub const CLI_VERSION_UNTESTED: &str = "cli_version_untested";

// -------------------- process control (orch.proc)

/// symlink, relative path or inside the workdir
pub const LAUNCH_FILES_UNSAFE: &str = "launch_files_unsafe";
/// OSError while writing them
pub const LAUNCH_FILES_FAILED: &str = "launch_files_failed";
pub const SPAWN_FAILED: &str = "spawn_failed";
/// output arrived but no init event: likely format drift
pub const INIT_TIMEOUT: &str = "init_timeout";
/// a watched file's hash changed during the run (§14 P0)
pub const SETTINGS_CHANGED: &str = "settings_changed";
/// A login-home file the CLI reads holds what would weaken the next launch: an MCP server,
/// an allow rule, a hook, the API route (agy login homes, §6.3). Checked by content.
pub const HOME_FILE_UNSAFE: &str = "home_file_unsafe";
/// Another orch process (a paid P0 check, `orch-p0 agy-login`, the manager) holds the
/// launch's login home (`orch.homelock`): not started, tried again later (DN-20).
pub const LOGIN_HOME_BUSY: &str = "login_home_busy";

// -------------------- detection (orch.adapters.detect)

pub const EXE_RELATIVE: &str = "exe_relative";
pub const EXE_MISSING: &str = "exe_missing";
pub const EXE_NOT_EXECUTABLE: &str = "exe_not_executable";
pub const EXE_LAUNCH_FAILED: &str = "exe_launch_failed";
/// a --version/--help command did not finish
pub const DETECT_TIMEOUT: &str = "timeout";
pub const NONZERO_EXIT: &str = "nonzero_exit";
pub const VERSION_UNPARSABLE: &str = "version_unparsable";
/// §4.7: refuse to start
pub const VERSION_OUT_OF_RANGE: &str = "version_out_of_range";
pub const TESTED_VERSIONS_INVALID: &str = "tested_versions_invalid";
pub const MISSING_FLAGS: &str = "missing_flags";
/// The CLI refused to run because the vendor no longer accepts this version (§4.7). Not a
/// drift: going back to an older copy cannot help; a newer CLI on PATH is followed instead.
pub const CLI_UPGRADE_REQUIRED: &str = "cli_upgrade_required";

// -------------------- groups

// Attempt runner (orch.attempt)
/// spawned launch is not the wrap of the checked one
pub const WRAPPED_MISMATCH: &str = "wrapped_launch_mismatch";

// Judge post-checks (§8.2, §8.5; orch.judge)
/// §8.2: the build worker group must be gone first
pub const JUDGE_BUILDER_ALIVE: &str = "judge_builder_alive";
/// the adapter refused to build the R0 launch
pub const JUDGE_LAUNCH_INVALID: &str = "judge_launch_invalid";
/// launch files, precheck or spawn failed
pub const JUDGE_NOT_STARTED: &str = "judge_not_started";
/// §8.2 "zero file changes" broken: lock breach
pub const JUDGE_SNAPSHOT_CHANGED: &str = "judge_snapshot_changed";
/// a tool outside the R0 allowlist ran: lock breach
pub const JUDGE_FORBIDDEN_TOOL: &str = "judge_forbidden_tool";
/// tried, refused by the CLI
pub const JUDGE_FORBIDDEN_TOOL_REFUSED: &str = "judge_forbidden_tool_refused";
/// blindness (§8.2) not guaranteed
pub const JUDGE_READ_OUTSIDE_SNAPSHOT: &str = "judge_read_outside_snapshot";
/// structured output fails the verdict schema
pub const JUDGE_OUTPUT_INVALID: &str = "judge_output_invalid";
/// informational (§4.6, §8.4)
pub const JUDGE_SERVED_MODEL_DIFFERS: &str = "judge_served_model_differs";
// Verdict-against-findings and reading rules (code-enforcement round, 2026-12-07). Each is
// recorded per verdict and offering first (§8.6, store.record_judge_problem), then enforced.
/// a PASS that lists a high finding (DN-08 a)
pub const JUDGE_PASS_WITH_HIGH: &str = "judge_pass_with_high";
/// PASS_CONDITIONAL whose findings all name paths outside owns_paths (DN-08 b) ...
pub const JUDGE_FIX_OUTSIDE_OWNS: &str = "judge_fix_outside_owns";
/// ... and those paths are acceptance or protected paths: a card problem (DN-08 b).
pub const JUDGE_FIX_ON_FIXED_PATHS: &str = "judge_fix_on_fixed_paths";
/// a file cut from the diff was not read (DN-26)
pub const JUDGE_DIFF_UNREAD: &str = "judge_diff_unread";
/// agy judge ended 429 with quota left (DN-12)
pub const JUDGE_AGY_429_QUOTA_LEFT: &str = "judge_agy_429_quota_left";

// -------------------- groups

/// `adapter.precheck` refused the launch; nothing was spawned.
pub const PRECHECK: &[&str] = &[
    FLAG_BARE,
    FLAG_RESUME,
    FLAG_BYPASS_PERMISSIONS,
    FORBIDDEN_FLAG,
    FLAG_PRINT_MISSING,
    FLAG_STRICT_MCP_MISSING,
    FLAG_RESTRICTED_MISSING,
    FLAG_MISSING,
    UNEXPECTED_ARGUMENT,
    PROMPT_STARTS_WITH_DASH,
    NO_INPUT,
    STDIN_NOT_PIPE,
    OUTPUT_FORMAT,
    MISSING_MODE,
    MODE_NOT_ALLOWED,
    MISSING_MODEL,
    SANDBOX_MISSING,
    ROLE_MODE_MISMATCH,
    ROLE_ALLOW_RULE,
    COMMANDER_BUILTIN_TOOLS,
    R0_TOOLS_NOT_READ_ONLY,
    MULTIPLE_CREDENTIALS,
    NO_CREDENTIAL,
    ENV_FORBIDDEN_KEY,
    VENDOR_ENV,
    ENV_RETRY_WATCHDOG,
    ENV_SCRUB_OFF,
    ENV_INSTRUCTIONS_ON,
    AUTOUPDATER_ENABLED,
    HOME_MISSING,
    CONFIG_DIR_MISSING,
    CONFIG_DIR_INSIDE_WORKDIR,
    FILE_INSIDE_WORKDIR,
    FILE_NOT_MANAGED,
    SETTINGS_NOT_WRITTEN,
    SETTINGS_INVALID,
    SETTINGS_API_KEY_HELPER,
    SETTINGS_ENV_BLOCK,
    SETTINGS_FORBIDDEN_KEY,
    SETTINGS_BYPASS_MODE,
    SANDBOX_NOT_ENFORCED,
    TERMINAL_SANDBOX_OFF,
    TOOL_PERMISSION,
    TOOL_PERMISSION_ALWAYS_PROCEED,
    PERMISSIONS_ALLOW_NOT_EMPTY,
    LOCKDOWN_DENY_MISSING,
    WRITE_DENY_MISSING,
    MODEL_PROVIDER_SET,
    G1_CREDITS_ENABLED,
    G1_CREDITS_NOT_EXPLICIT,
    MCP_CONFIG_INVALID,
    MCP_CONFIG_MISMATCH,
    WORKSPACE_RULES_PRESENT,
];

/// `adapter.check_init` found that the init event differs from the launch; the run is stopped at once (§7.2).
pub const INIT_CHECK: &[&str] = &[
    TOOLS_MISMATCH,
    COMMANDER_FORBIDDEN_TOOL,
    MCP_NOT_ALLOWED,
    MCP_NOT_CONNECTED,
    AUTH_SOURCE_MISMATCH,
    PERMISSION_MODE_MISMATCH,
    INIT_PERMISSION_MODE_MISSING,
    MODEL_MISMATCH,
    SANDBOX_UNAVAILABLE,
    CWD_MISMATCH,
    CLI_VERSION_MISSING,
    CLI_VERSION_UNTESTED,
];

/// The process layer could not start the run or saw drift around it.
pub const PROC: &[&str] = &[
    LAUNCH_FILES_UNSAFE,
    LAUNCH_FILES_FAILED,
    SPAWN_FAILED,
    INIT_TIMEOUT,
    SETTINGS_CHANGED,
    HOME_FILE_UNSAFE,
    LOGIN_HOME_BUSY,
];

/// Binary detection refuses the binary (§4.7).
pub const DETECT: &[&str] = &[
    EXE_RELATIVE,
    EXE_MISSING,
    EXE_NOT_EXECUTABLE,
    EXE_LAUNCH_FAILED,
    DETECT_TIMEOUT,
    NONZERO_EXIT,
    VERSION_UNPARSABLE,
    VERSION_OUT_OF_RANGE,
    TESTED_VERSIONS_INVALID,
    MISSING_FLAGS,
    CLI_UPGRADE_REQUIRED,
];

/// Judge post-checks (§8.2, §8.5).
pub const JUDGE: &[&str] = &[
    JUDGE_BUILDER_ALIVE,
    JUDGE_LAUNCH_INVALID,
    JUDGE_NOT_STARTED,
    JUDGE_SNAPSHOT_CHANGED,
    JUDGE_FORBIDDEN_TOOL,
    JUDGE_FORBIDDEN_TOOL_REFUSED,
    JUDGE_READ_OUTSIDE_SNAPSHOT,
    JUDGE_OUTPUT_INVALID,
    JUDGE_SERVED_MODEL_DIFFERS,
    JUDGE_PASS_WITH_HIGH,
    JUDGE_FIX_OUTSIDE_OWNS,
    JUDGE_FIX_ON_FIXED_PATHS,
    JUDGE_DIFF_UNREAD,
    JUDGE_AGY_429_QUOTA_LEFT,
];

/// The attempt runner.
pub const ATTEMPT: &[&str] = &[WRAPPED_MISMATCH];

/// Codes that classify the attempt as `harness_drift` (§5): [`INIT_CHECK`] and three more.
pub const HARNESS_DRIFT: &[&str] = &[
    TOOLS_MISMATCH,
    COMMANDER_FORBIDDEN_TOOL,
    MCP_NOT_ALLOWED,
    MCP_NOT_CONNECTED,
    AUTH_SOURCE_MISMATCH,
    PERMISSION_MODE_MISMATCH,
    INIT_PERMISSION_MODE_MISSING,
    MODEL_MISMATCH,
    SANDBOX_UNAVAILABLE,
    CWD_MISMATCH,
    CLI_VERSION_MISSING,
    CLI_VERSION_UNTESTED,
    INIT_TIMEOUT,
    SETTINGS_CHANGED,
    HOME_FILE_UNSAFE,
];

/// Every code, in the order it is declared above.
pub const ALL: &[&str] = &[
    FLAG_BARE,
    FLAG_RESUME,
    FLAG_BYPASS_PERMISSIONS,
    FORBIDDEN_FLAG,
    FLAG_PRINT_MISSING,
    FLAG_STRICT_MCP_MISSING,
    FLAG_RESTRICTED_MISSING,
    FLAG_MISSING,
    UNEXPECTED_ARGUMENT,
    PROMPT_STARTS_WITH_DASH,
    NO_INPUT,
    STDIN_NOT_PIPE,
    OUTPUT_FORMAT,
    MISSING_MODE,
    MODE_NOT_ALLOWED,
    MISSING_MODEL,
    SANDBOX_MISSING,
    ROLE_MODE_MISMATCH,
    ROLE_ALLOW_RULE,
    COMMANDER_BUILTIN_TOOLS,
    R0_TOOLS_NOT_READ_ONLY,
    MULTIPLE_CREDENTIALS,
    NO_CREDENTIAL,
    ENV_FORBIDDEN_KEY,
    VENDOR_ENV,
    ENV_RETRY_WATCHDOG,
    ENV_SCRUB_OFF,
    ENV_INSTRUCTIONS_ON,
    AUTOUPDATER_ENABLED,
    HOME_MISSING,
    CONFIG_DIR_MISSING,
    CONFIG_DIR_INSIDE_WORKDIR,
    FILE_INSIDE_WORKDIR,
    FILE_NOT_MANAGED,
    SETTINGS_NOT_WRITTEN,
    SETTINGS_INVALID,
    SETTINGS_API_KEY_HELPER,
    SETTINGS_ENV_BLOCK,
    SETTINGS_FORBIDDEN_KEY,
    SETTINGS_BYPASS_MODE,
    SANDBOX_NOT_ENFORCED,
    TERMINAL_SANDBOX_OFF,
    TOOL_PERMISSION,
    TOOL_PERMISSION_ALWAYS_PROCEED,
    PERMISSIONS_ALLOW_NOT_EMPTY,
    LOCKDOWN_DENY_MISSING,
    WRITE_DENY_MISSING,
    MODEL_PROVIDER_SET,
    G1_CREDITS_ENABLED,
    G1_CREDITS_NOT_EXPLICIT,
    MCP_CONFIG_INVALID,
    MCP_CONFIG_MISMATCH,
    WORKSPACE_RULES_PRESENT,
    TOOLS_MISMATCH,
    COMMANDER_FORBIDDEN_TOOL,
    MCP_NOT_ALLOWED,
    MCP_NOT_CONNECTED,
    AUTH_SOURCE_MISMATCH,
    PERMISSION_MODE_MISMATCH,
    INIT_PERMISSION_MODE_MISSING,
    MODEL_MISMATCH,
    SANDBOX_UNAVAILABLE,
    CWD_MISMATCH,
    CLI_VERSION_MISSING,
    CLI_VERSION_UNTESTED,
    LAUNCH_FILES_UNSAFE,
    LAUNCH_FILES_FAILED,
    SPAWN_FAILED,
    INIT_TIMEOUT,
    SETTINGS_CHANGED,
    HOME_FILE_UNSAFE,
    LOGIN_HOME_BUSY,
    EXE_RELATIVE,
    EXE_MISSING,
    EXE_NOT_EXECUTABLE,
    EXE_LAUNCH_FAILED,
    DETECT_TIMEOUT,
    NONZERO_EXIT,
    VERSION_UNPARSABLE,
    VERSION_OUT_OF_RANGE,
    TESTED_VERSIONS_INVALID,
    MISSING_FLAGS,
    CLI_UPGRADE_REQUIRED,
    WRAPPED_MISMATCH,
    JUDGE_BUILDER_ALIVE,
    JUDGE_LAUNCH_INVALID,
    JUDGE_NOT_STARTED,
    JUDGE_SNAPSHOT_CHANGED,
    JUDGE_FORBIDDEN_TOOL,
    JUDGE_FORBIDDEN_TOOL_REFUSED,
    JUDGE_READ_OUTSIDE_SNAPSHOT,
    JUDGE_OUTPUT_INVALID,
    JUDGE_SERVED_MODEL_DIFFERS,
    JUDGE_PASS_WITH_HIGH,
    JUDGE_FIX_OUTSIDE_OWNS,
    JUDGE_FIX_ON_FIXED_PATHS,
    JUDGE_DIFF_UNREAD,
    JUDGE_AGY_429_QUOTA_LEFT,
];

/// The code is one of [`ALL`].
#[must_use]
pub fn is_known(code: &str) -> bool {
    ALL.contains(&code)
}

/// The code classifies an attempt as `harness_drift` (§5).
#[must_use]
pub fn is_harness_drift(code: &str) -> bool {
    HARNESS_DRIFT.contains(&code)
}
