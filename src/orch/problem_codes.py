"""Problem codes emitted by the adapters, detection and process control.

A ``Problem`` (orch.types) refuses a launch or stops a run (§4.7, §5, §7.2).
Callers match on these constants, never on the detail text. The values are
stable strings that end up in logs and the attempt record.

Groups (frozensets at the bottom) say where a code comes from:

- ``PRECHECK``: ``adapter.precheck`` refused the launch, nothing was spawned.
- ``INIT_CHECK``: ``adapter.check_init`` found the init event differs from the
  launch; the run is stopped at once (§7.2).
- ``PROC``: ``orch.proc`` could not start the run or saw drift around it.
- ``DETECT``: ``orch.adapters.detect`` refuses the binary (§4.7).
- ``HARNESS_DRIFT``: codes that classify the attempt as harness_drift (§5:
  expected event missing, flag rejected, settings mismatch).
"""

from __future__ import annotations

# -------------------- argv (precheck)
# Flags the manager never passes, or must always pass (§7.2, §16.8).

FLAG_BARE = "flag_bare"  # claude --bare skips the setup-token (§1.18)
FLAG_RESUME = "flag_resume"  # resume or fork an old session; each attempt starts fresh
FLAG_BYPASS_PERMISSIONS = "flag_bypass_permissions"
FORBIDDEN_FLAG = "forbidden_flag"  # agy: resume, bypass, remote, extra workspace dirs
FLAG_PRINT_MISSING = "flag_print_missing"  # claude without -p/--print
FLAG_STRICT_MCP_MISSING = "flag_strict_mcp_missing"
FLAG_RESTRICTED_MISSING = "flag_restricted_missing"  # claude R0 and commander lock (§7.2, §16.8)
FLAG_MISSING = "flag_missing"  # a required flag with a value is absent
UNEXPECTED_ARGUMENT = "unexpected_argument"  # agy positional argument
PROMPT_STARTS_WITH_DASH = "prompt_starts_with_dash"  # agy would read it as a flag
NO_INPUT = "no_input"  # agy: neither -p nor --input-format stream-json
STDIN_NOT_PIPE = "stdin_not_pipe"  # stream-json input without a stdin pipe
OUTPUT_FORMAT = "output_format"  # not stream-json
MISSING_MODE = "missing_mode"  # agy -p defaults to auto since 1.5.7 (§7.2)
MODE_NOT_ALLOWED = "mode_not_allowed"  # agy auto mode before P0 measures it (§7.2)
MISSING_MODEL = "missing_model"  # model always explicit (§7.2)
SANDBOX_MISSING = "sandbox_missing"  # agy worker without --sandbox (§7.1)
ROLE_MODE_MISMATCH = "role_mode_mismatch"  # configured permission mode is not the role's mode
ROLE_ALLOW_RULE = "role_allow_rule"  # claude allow rule beyond the role's lock (§7.2 scrub)
COMMANDER_BUILTIN_TOOLS = "commander_builtin_tools"  # claude commander needs --tools "" (§16.8)
R0_TOOLS_NOT_READ_ONLY = "r0_tools_not_read_only"  # claude R0 tools beyond Read/Glob/Grep (§7.1)

# -------------------- credentials and env (precheck)
# One credential per launch, no route switches, no auto-update (§4.7, §6.3, §7.2).

MULTIPLE_CREDENTIALS = "multiple_credentials"
NO_CREDENTIAL = "no_credential"
ENV_FORBIDDEN_KEY = "env_forbidden_key"  # moves the CLI to another route or provider
VENDOR_ENV = "vendor_env"  # agy: any GEMINI_/GOOGLE_/AGY_/... key
ENV_RETRY_WATCHDOG = "env_retry_watchdog"  # the manager waits for resets itself
ENV_SCRUB_OFF = "env_scrub_off"  # claude CLAUDE_CODE_SUBPROCESS_ENV_SCRUB != 1
ENV_INSTRUCTIONS_ON = "env_instructions_on"  # claude CLAUDE.md or auto memory not turned off (DN-06)
AUTOUPDATER_ENABLED = "autoupdater_enabled"
HOME_MISSING = "home_missing"
CONFIG_DIR_MISSING = "config_dir_missing"  # claude CLAUDE_CONFIG_DIR
CONFIG_DIR_INSIDE_WORKDIR = "config_dir_inside_workdir"

# -------------------- launch files and settings (precheck)
# Files the manager writes, and the settings inside them (§6.3, §7.2, §12, §19.2).

FILE_INSIDE_WORKDIR = "file_inside_workdir"  # the worker could edit it
FILE_NOT_MANAGED = "file_not_managed"  # a flag names a file the launch does not write
SETTINGS_NOT_WRITTEN = "settings_not_written"
SETTINGS_INVALID = "settings_invalid"
SETTINGS_API_KEY_HELPER = "settings_api_key_helper"
SETTINGS_ENV_BLOCK = "settings_env_block"
SETTINGS_FORBIDDEN_KEY = "settings_forbidden_key"
SETTINGS_BYPASS_MODE = "settings_bypass_mode"
SANDBOX_NOT_ENFORCED = "sandbox_not_enforced"  # claude Bash without failIfUnavailable sandbox
TERMINAL_SANDBOX_OFF = "terminal_sandbox_off"  # agy enableTerminalSandbox not true
TOOL_PERMISSION = "tool_permission"  # agy R1 toolPermission not proceed-in-sandbox
TOOL_PERMISSION_ALWAYS_PROCEED = "tool_permission_always_proceed"
PERMISSIONS_ALLOW_NOT_EMPTY = "permissions_allow_not_empty"
LOCKDOWN_DENY_MISSING = "lockdown_deny_missing"  # agy R0/commander deny rules (§7.1, §16.8)
#: A claude R1 launch lacks an Edit deny rule of its ``Launch.write_deny`` globs (DN-33).
WRITE_DENY_MISSING = "write_deny_missing"
MODEL_PROVIDER_SET = "model_provider_set"  # agy modelProvider moves off the subscription (§1.1)
G1_CREDITS_ENABLED = "g1_credits_enabled"  # useG1Credits on while policy is off (§19.2)
G1_CREDITS_NOT_EXPLICIT = "g1_credits_not_explicit"
MCP_CONFIG_INVALID = "mcp_config_invalid"
MCP_CONFIG_MISMATCH = "mcp_config_mismatch"
#: A workspace rule file at the top of the workdir that the CLI would put into the model
#: (agy AGENTS.md, GEMINI.md, .agents/; §7.2, §9.3). orch hides them from its workdirs.
WORKSPACE_RULES_PRESENT = "workspace_rules_present"

# -------------------- init event (check_init)
# The init event must match the launch, else harness_drift (§7.2, §14 P0).

TOOLS_MISMATCH = "tools_mismatch"
COMMANDER_FORBIDDEN_TOOL = "commander_forbidden_tool"  # §14 P0 commander lock, §16.8
MCP_NOT_ALLOWED = "mcp_not_allowed"
MCP_NOT_CONNECTED = "mcp_not_connected"
AUTH_SOURCE_MISMATCH = "auth_source_mismatch"  # wrong auth route (§6.3)
PERMISSION_MODE_MISMATCH = "permission_mode_mismatch"  # e.g. an ignored --settings file
INIT_PERMISSION_MODE_MISSING = "init_permission_mode_missing"
MODEL_MISMATCH = "model_mismatch"
#: The CLI reports no sandbox for a launch that runs commands (§7.1): agy for a writing
#: role, claude (init ``sandbox_enabled`` false) for one with Bash.
SANDBOX_UNAVAILABLE = "sandbox_unavailable"
CWD_MISMATCH = "cwd_mismatch"
CLI_VERSION_MISSING = "cli_version_missing"
CLI_VERSION_UNTESTED = "cli_version_untested"  # §4.7 tested range

# -------------------- process control (orch.proc)

LAUNCH_FILES_UNSAFE = "launch_files_unsafe"  # symlink, relative path or inside the workdir
LAUNCH_FILES_FAILED = "launch_files_failed"  # OSError while writing them
SPAWN_FAILED = "spawn_failed"
INIT_TIMEOUT = "init_timeout"  # output arrived but no init event: likely format drift
SETTINGS_CHANGED = "settings_changed"  # a watched file's hash changed during the run (§14 P0)
#: A login-home file the CLI reads holds what would weaken the next launch: an MCP server,
#: an allow rule, a hook, the API route (agy login homes, §6.3). Checked by content.
HOME_FILE_UNSAFE = "home_file_unsafe"
#: Another orch process (a paid P0 check, ``orch-p0 agy-login``, the manager) holds the
#: launch's login home (``orch.homelock``): not started, tried again later (DN-20).
LOGIN_HOME_BUSY = "login_home_busy"

# -------------------- detection (orch.adapters.detect)

EXE_RELATIVE = "exe_relative"
EXE_MISSING = "exe_missing"
EXE_NOT_EXECUTABLE = "exe_not_executable"
EXE_LAUNCH_FAILED = "exe_launch_failed"
DETECT_TIMEOUT = "timeout"  # a --version/--help command did not finish
NONZERO_EXIT = "nonzero_exit"
VERSION_UNPARSABLE = "version_unparsable"
VERSION_OUT_OF_RANGE = "version_out_of_range"  # §4.7: refuse to start
TESTED_VERSIONS_INVALID = "tested_versions_invalid"
MISSING_FLAGS = "missing_flags"
#: The CLI refused to run because the vendor no longer accepts this version (§4.7). Not a
#: drift: going back to an older copy cannot help; a newer CLI on PATH is followed instead.
CLI_UPGRADE_REQUIRED = "cli_upgrade_required"

# -------------------- groups

# Attempt runner (orch.attempt)
WRAPPED_MISMATCH = "wrapped_launch_mismatch"  # spawned launch is not the wrap of the checked one

# Judge post-checks (§8.2, §8.5; orch.judge)
JUDGE_BUILDER_ALIVE = "judge_builder_alive"  # §8.2: the build worker group must be gone first
JUDGE_LAUNCH_INVALID = "judge_launch_invalid"  # the adapter refused to build the R0 launch
JUDGE_NOT_STARTED = "judge_not_started"  # launch files, precheck or spawn failed
JUDGE_SNAPSHOT_CHANGED = "judge_snapshot_changed"  # §8.2 '파일 변경 0건' broken: lock breach
JUDGE_FORBIDDEN_TOOL = "judge_forbidden_tool"  # a tool outside the R0 allowlist ran: lock breach
JUDGE_FORBIDDEN_TOOL_REFUSED = "judge_forbidden_tool_refused"  # tried, refused by the CLI
JUDGE_READ_OUTSIDE_SNAPSHOT = "judge_read_outside_snapshot"  # blindness (§8.2) not guaranteed
JUDGE_OUTPUT_INVALID = "judge_output_invalid"  # structured output fails the verdict schema
JUDGE_SERVED_MODEL_DIFFERS = "judge_served_model_differs"  # informational (§4.6, §8.4)
# Verdict-against-findings and reading rules (code-enforcement round, 2026-12-07). Each is
# recorded per verdict and offering first (§8.6, store.record_judge_problem), then enforced.
JUDGE_PASS_WITH_HIGH = "judge_pass_with_high"  # a PASS that lists a high finding (DN-08 a)
#: PASS_CONDITIONAL whose findings all name paths outside owns_paths (DN-08 b) ...
JUDGE_FIX_OUTSIDE_OWNS = "judge_fix_outside_owns"
#: ... and those paths are acceptance or protected paths: a card problem (DN-08 b).
JUDGE_FIX_ON_FIXED_PATHS = "judge_fix_on_fixed_paths"
JUDGE_DIFF_UNREAD = "judge_diff_unread"  # a file cut from the diff was not read (DN-26)
JUDGE_AGY_429_QUOTA_LEFT = "judge_agy_429_quota_left"  # agy judge ended 429 with quota left (DN-12)


PRECHECK = frozenset(
    {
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
    }
)

INIT_CHECK = frozenset(
    {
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
    }
)

PROC = frozenset(
    {
        LAUNCH_FILES_UNSAFE,
        LAUNCH_FILES_FAILED,
        SPAWN_FAILED,
        INIT_TIMEOUT,
        SETTINGS_CHANGED,
        HOME_FILE_UNSAFE,
        LOGIN_HOME_BUSY,
    }
)

DETECT = frozenset(
    {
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
    }
)

JUDGE = frozenset(
    {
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
    }
)

ATTEMPT = frozenset({WRAPPED_MISMATCH})

#: Run problems that make the attempt harness_drift (§5, §7.2, §14 P0). Precheck and
#: detection problems are not here: nothing ran, so there is no attempt outcome.
HARNESS_DRIFT = INIT_CHECK | {SETTINGS_CHANGED, INIT_TIMEOUT, HOME_FILE_UNSAFE}

#: Every known code.
ALL = PRECHECK | INIT_CHECK | PROC | DETECT | JUDGE | ATTEMPT
