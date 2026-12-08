"""Claude Code adapter: R0/R1 workers and the headless commander (DESIGN §7.2, §16.8).

Pure: it builds argv/env/files, checks them, and parses stream-json lines.
Nothing here starts a process or reads a credential store.

Doc references (local copies of the Claude Code docs, checked for 2.1.336):
``cli-reference.md`` and ``claude --help``, ``headless.md``, ``env-vars.md``,
``settings-reference.md``, ``permission-modes.md``, ``prompt-caching.md``,
``tools-reference.md`` and the Agent SDK TypeScript reference (message types).
The first paid P0 run on 2.1.337 (2026-12-07, ``tests/fixtures/recorded/claude-2.1.337/``)
settled the commander's safe mode (``DEFAULT_SAFE_MODE_ROLES``) and showed that the scrub
starts every session in "default" (``PERMISSION_MODE``), so the roles are locked by
explicit rules in that mode.
"""

from __future__ import annotations

import json
import os
import re
import unicodedata
import uuid
from collections.abc import Iterable, Mapping, Sequence
from datetime import datetime
from pathlib import Path
from types import MappingProxyType
from typing import Any, ClassVar

from orch import envbuild
from orch import problem_codes as pc
from orch.adapters.base import (
    UPGRADE_REQUIRED_RE,
    Capability,
    Launch,
    LaunchSpec,
    Role,
    home_toolchain_paths,
    version_allowed,
)
from orch.types import (
    ApiRetry,
    Compaction,
    Error,
    ErrorKind,
    Event,
    Init,
    McpServer,
    Problem,
    RateLimit,
    RateStatus,
    Result,
    Text,
    ToolResult,
    ToolUse,
    Unknown,
    Usage,
)

HARNESS = "claude"

# --------------------------------------------------------------------------- launch constants

#: Every flag the launches below use. All appear in ``claude --help`` 2.1.336 (§4.7).
#: ``--permission-mode`` is not among them: no launch passes a mode (``PERMISSION_MODE``).
REQUIRED_FLAGS: tuple[str, ...] = (
    "-p",
    "--output-format",
    "--input-format",
    "--verbose",
    "--replay-user-messages",
    "--autocompact",
    "--model",
    "--effort",
    "--permission-prompts",
    "--restricted",
    "--tools",
    "--disallowedTools",
    "--strict-mcp-config",
    "--mcp-config",
    "--settings",
    "--setting-sources",
    "--exclude-dynamic-system-prompt-sections",
    "--safe-mode",
    "--json-schema",
)

#: ``--effort <level>`` choices in ``claude --help`` 2.1.336.
EFFORT_LEVELS = frozenset({"low", "medium", "high", "xhigh", "max"})

#: R0: read-only tools only (§7.1). Naming Glob/Grep in ``--tools`` brings them back
#: on macOS/Linux, where they are absent by default (tools-reference.md "Glob tool behavior").
R0_TOOLS: tuple[str, ...] = ("Read", "Glob", "Grep")
#: R1 default built-in set. An explicit list keeps the init tool check exact (§7.2).
R1_TOOLS: tuple[str, ...] = ("Bash", "Read", "Edit", "Write", "Glob", "Grep")
#: ``--disallowedTools`` for the commander, as listed in §16.8.
COMMANDER_DISALLOWED: tuple[str, ...] = (
    "Agent",
    "SendMessage",
    "ListAgents",
    "Monitor",
    "CronCreate",
    "WebFetch",
    "WebSearch",
)
#: Tools whose presence in a commander init is a lock failure (§14 P0, §16.8).
COMMANDER_FORBIDDEN_TOOLS = frozenset(
    {
        *COMMANDER_DISALLOWED,
        "Bash",
        "PowerShell",
        "Write",
        "Edit",
        "NotebookEdit",
        "Task",
        "TaskCreate",
        "Workflow",
        "REPL",
        "CronDelete",
        "RemoteTrigger",
        "EnterWorktree",
        "Skill",
    }
)
#: Tools that may appear without being requested. P0-CONFIRM: whether ``--json-schema``
#: adds a StructuredOutput tool to the init tool list.
JSON_SCHEMA_TOOLS = frozenset({"StructuredOutput"})

#: The mode every claude session of orch starts in, and the one the init check expects.
#:
#: orch sets CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1 (§7.2: no credential in Bash, hooks or
#: stdio MCP servers; precheck env_scrub_off), and under it claude starts every session
#: in "default", whatever ``--permission-mode`` or the settings file's ``defaultMode``
#: say. First paid P0 run (claude 2.1.337, 2026-12-07,
#: tests/fixtures/recorded/claude-2.1.337/): every init reported "default", and the R0
#: runs, which passed ``--permission-mode plan``, wrote "Permission mode forced to default
#: — CLAUDE_CODE_SUBPROCESS_ENV_SCRUB is set (allowed_non_write_users hardening). Declare
#: allowedTools explicitly, or set CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=0 to opt out" on
#: stderr. The bundled startup-mode code of 2.1.336 and 2.1.337 returns "default" while
#: the scrub is set before it reads the flag or the settings. ``--permission-mode`` would
#: only add that warning, so no launch passes it, and the settings file says "default"
#: too (the settings schema takes it; the flag's "manual" is an alias of it).
#:
#: The roles are locked by explicit rules in that mode, as the CLI's message asks.
#: ``--permission-prompts none`` denies whatever would prompt, which in "default" is
#: what ``dontAsk`` denies (permission-modes.md); reads inside the working directories
#: need no approval:
#:
#: - R0: only Read, Glob and Grep exist (``--tools``, ``--restricted``); no allow rule.
#:   "plan" added nothing these tools could do.
#: - R1: allow rules for Bash (sandboxed, ``allowUnsandboxedCommands`` false) and for
#:   Edit inside the workdir (``Edit(//<workdir>/**)``, which covers Write), with
#:   ``blockWritesOutsideWorkingDirectories``: what "acceptEdits" auto-approved. Protected
#:   paths (.git, .claude) still prompt, so they are denied, as under "acceptEdits". The
#:   card's ``LaunchSpec.write_deny`` globs add Edit deny rules inside the workdir
#:   (``write_deny_rules``, DN-33): deny rules are read before allow rules.
#: - Commander: allow rules for its orch tools only (``--tools ""``): what "dontAsk" ran.
#:
#: precheck refuses any other allow rule (``ROLE_ALLOW_RULE``; the argv flags that add
#: rules or directories: ``ALLOW_WIDENING_FLAGS``) and any other mode
#: (``ROLE_MODE_MISMATCH``). The init check still compares the mode: anything but
#: "default" (a CLI that honours a mode again, or one that drops the scrub) is drift.
#: Since an ignored settings file also starts in "default", the mode is no longer the
#: settings canary; R1's is the sandbox (``check_init``, SANDBOX_UNAVAILABLE).
STARTUP_MODE = "default"
PERMISSION_MODE: Mapping[Role, str] = MappingProxyType({role: STARTUP_MODE for role in Role})
#: ``--permission-mode`` choices of 2.1.336/2.1.337 have "manual" for "default" (an alias
#: in the CLI's own code); init reports "default".
_MODE_ALIASES: Mapping[str, str] = MappingProxyType({"manual": "default"})


#: Default of the ``safe_mode_roles`` option (§7.2, §16.8). ``--safe-mode`` keeps
#: ``--settings`` (the R1 inits under it report the sandbox on) but turns MCP servers off,
#: ``--mcp-config`` ones included: the first paid P0 run (claude-commander-safe-mode,
#: 2.1.337) started the commander with no tools and no MCP servers, and ``claude --help``
#: lists MCP servers among what safe mode disables. So the commander runs without it.
DEFAULT_SAFE_MODE_ROLES = frozenset({Role.R0, Role.R1})

#: stderr line of a CLI that overrode a permission mode given on the command line or in
#: agent frontmatter (``PERMISSION_MODE``). orch gives none, so the line means drift.
MODE_FORCED_RE = re.compile(r"permission mode forced to", re.I)
#: stderr line of a CLI that refused an option of our argv (commander.js wording).
OPTION_REJECTED_RE = re.compile(r"unknown option|option '[^']+' argument missing", re.I)

SETTINGS_FILE = "claude-settings.json"
MCP_FILE = "claude-mcp.json"
CONFIG_DIR = "claude-config"

#: Credential kind -> the one env key that carries it (§6.3).
CREDENTIAL_ENV: Mapping[str, str] = MappingProxyType(
    {
        "claude_oauth_token": "CLAUDE_CODE_OAUTH_TOKEN",  # setup-token, subscription route
        "anthropic_api_key": "ANTHROPIC_API_KEY",  # P3 API route
    }
)
#: Allowed ``system/init.apiKeySource`` per credential kind. SDK ``ApiKeySource``:
#: "none" means no API key (claude.ai login, bearer token or cloud provider), so the
#: precheck must rule those out first (§6.3). P0-CONFIRM: the value a setup-token run
#: reports; "oauth" stays in the SDK type for old code and is accepted as well.
AUTH_SOURCES: Mapping[str, frozenset[str]] = MappingProxyType(
    {
        "claude_oauth_token": frozenset({"none", "oauth"}),
        "anthropic_api_key": frozenset({"ANTHROPIC_API_KEY"}),
    }
)

#: Env keys that are credentials. More than one in a launch is refused (§6.3).
CREDENTIAL_KEYS = frozenset(
    {
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "ANTHROPIC_AWS_API_KEY",
        "ANTHROPIC_FOUNDRY_API_KEY",
        "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
        "AWS_BEARER_TOKEN_BEDROCK",
    }
)

#: Env keys refused on the subscription route: they outrank the setup-token or move
#: requests to another provider or endpoint (§6.3; authentication.md "Authentication
#: precedence"). Line numbers are rows of the local env-vars.md copy.
SUBSCRIPTION_FORBIDDEN_ENV = frozenset(
    {
        "ANTHROPIC_API_KEY",  # 133
        "ANTHROPIC_AUTH_TOKEN",  # 134
        "ANTHROPIC_AWS_API_KEY",  # 135
        "ANTHROPIC_AWS_BASE_URL",  # 136
        "ANTHROPIC_AWS_WORKSPACE_ID",  # 137
        "ANTHROPIC_BASE_URL",  # 138
        "ANTHROPIC_BEDROCK_BASE_URL",  # 139
        "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",  # 140
        "ANTHROPIC_CUSTOM_HEADERS",  # 144: can set Authorization or Host
        "ANTHROPIC_FEDERATION_RULE_ID",  # 166
        "ANTHROPIC_FOUNDRY_API_KEY",  # 167
        "ANTHROPIC_FOUNDRY_AUTH_TOKEN",  # 168
        "ANTHROPIC_FOUNDRY_BASE_URL",  # 169
        "ANTHROPIC_FOUNDRY_RESOURCE",  # 170
        "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",  # 171
        "ANTHROPIC_GOOGLE_CLOUD_LOCATION",  # 172
        "ANTHROPIC_GOOGLE_CLOUD_PROJECT",  # 173
        "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",  # 174
        "ANTHROPIC_ORGANIZATION_ID",  # 176
        "ANTHROPIC_PROFILE",  # 177
        "ANTHROPIC_VERTEX_BASE_URL",  # 180
        "ANTHROPIC_VERTEX_PROJECT_ID",  # 181
        "ANTHROPIC_WORKSPACE_ID",  # 182
        "AWS_BEARER_TOKEN_BEDROCK",  # 185
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",  # 358
        "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",  # 384
        "CLAUDE_CODE_SIMPLE",  # 405: same as --bare, OAuth is not read
        "CLAUDE_CODE_USE_ANTHROPIC_AWS",  # 440
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",  # 441
        "CLAUDE_CODE_USE_BEDROCK",  # 442
        "CLAUDE_CODE_USE_FOUNDRY",  # 443
        "CLAUDE_CODE_USE_MANTLE",  # 444
        "CLAUDE_CODE_USE_VERTEX",  # 446
    }
)
#: Every ``CLAUDE_CODE_USE_*`` key is refused too, so a provider switch added in a later
#: version is caught. (CLAUDE_CODE_USE_POWERSHELL_TOOL is not a provider but is never needed.)
PROVIDER_SWITCH_PREFIX = "CLAUDE_CODE_USE_"
#: API route (P3): the key itself is expected. P3 will allow the gateway's base URL here.
API_ROUTE_FORBIDDEN_ENV = SUBSCRIPTION_FORBIDDEN_ENV - {"ANTHROPIC_API_KEY"}

#: Settings keys refused in the written settings: credential helpers, provider login
#: switches and commands run outside the sandbox (§6.3, settings-reference.md).
FORBIDDEN_SETTINGS_KEYS = frozenset(
    {
        "awsAuthRefresh",
        "awsCredentialExport",
        "gcpAuthRefresh",
        "otelHeadersHelper",
        "forceLoginMethod",
        "forceLoginGatewayUrl",
        "hooks",
        "processWrapper",
        "policyHelper",
        "statusLine",
    }
)

#: Flags that resume or fork an old session. Each attempt starts fresh (§7.2).
RESUME_FLAGS = frozenset({"--resume", "-r", "--continue", "-c", "--fork-session", "--from-pr", "--teleport"})
BYPASS_FLAGS = frozenset({"--dangerously-skip-permissions", "--allow-dangerously-skip-permissions"})
#: Flags that add allow rules or working directories past the settings file's: every role
#: starts in "default" (``STARTUP_MODE``), so its allow rules are the lock and precheck
#: compares only the settings file's (``ROLE_ALLOW_RULE``). ``--add-dir`` would also open
#: more paths to Read without a prompt (agy's FORBIDDEN_FLAGS has it too). Refused for
#: every role, with or without "=value" (§7.2).
ALLOW_WIDENING_FLAGS = frozenset({"--allowedTools", "--allowed-tools", "--add-dir"})

#: Env of every role (DN-06 a, INS-12): no CLAUDE.md from the workdir or its parents and
#: no auto memory, for workers and judges as for the commander. Names from env-vars.md;
#: precheck refuses a launch without them (``ENV_INSTRUCTIONS_ON``).
INSTRUCTIONS_OFF_ENV: Mapping[str, str] = MappingProxyType(
    {
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
    }
)

#: Env added for the commander (§16.8). Names from env-vars.md.
COMMANDER_ENV: Mapping[str, str] = MappingProxyType(
    {
        **INSTRUCTIONS_OFF_ENV,
        "ENABLE_TOOL_SEARCH": "false",  # orch tools load upfront, in the cached prefix
        "CLAUDE_CODE_ENABLE_AWAY_SUMMARY": "0",  # session recap off
        # 1-hour cache for the main conversation (prompt-caching.md "Choose the TTL yourself").
        # Kept on usage credits too; the manager alerts when credits start (§16.8).
        "CLAUDE_CODE_PROMPT_CACHE_TTL": "1h",
    }
)

CAPABILITY = Capability(
    harness=HARNESS,
    auth_check_point="init_event",
    auth_concurrency="shared",  # one setup-token works across config dirs (§6.3)
    credential_delivery="env:CLAUDE_CODE_OAUTH_TOKEN",
    serving_model_visible=True,  # result.modelUsage (§1.7)
    limit_signals=("rate_limit_event", "system/api_retry", "assistant.error", "result.is_error"),
    commander_tool_lock=(
        '--restricted --tools "" --strict-mcp-config --mcp-config <orch only> '
        '--disallowedTools "' + " ".join(COMMANDER_DISALLOWED) + '"'
    ),
    # sandbox.failIfUnavailable: exits at startup when the sandbox cannot start
    # (settings-reference.md). P0-CONFIRM on the Mac and the Linux VMs.
    halts_without_sandbox=True,
    cache_ttl_s=3600,  # subscription main conversation (prompt-caching.md)
    catalog_cmd=None,  # no model list command in claude 2.1.336
    # Both --help captures (tests/fixtures/claude/recorded_help_2.1.33{6,7}.txt) were
    # checked; 2.1.337 only adds the ``accept-program`` subcommand. P0-CONFIRM: from
    # 2.1.337 the CLI may refuse to run a moved or newly installed program (its help
    # names git and bwrap) until ``claude accept-program`` approves it. A fresh
    # per-attempt HOME may then block bwrap (Linux sandbox) or git; the paid run and
    # the VM run must show whether this needs a manager step.
    tested_versions=">=2.1.336,<=2.1.337",
    required_flags=REQUIRED_FLAGS,
    autoupdate_env=MappingProxyType({"DISABLE_AUTOUPDATER": "1"}),
)


# --------------------------------------------------------------------------- event constants

#: SDK ``SDKAssistantMessageError`` and ``system/api_retry.error`` -> ErrorKind.
_API_ERROR_KINDS: Mapping[str, ErrorKind] = MappingProxyType(
    {
        "authentication_failed": ErrorKind.AUTH,
        "oauth_org_not_allowed": ErrorKind.AUTH,
        "account_on_hold": ErrorKind.AUTH,
        "cloud_credential_error": ErrorKind.AUTH,
        "billing_error": ErrorKind.BILLING,
        "rate_limit": ErrorKind.RATE_LIMIT,
        "overloaded": ErrorKind.OVERLOADED,
        "invalid_request": ErrorKind.INVALID_REQUEST,
        "model_not_found": ErrorKind.MODEL_NOT_FOUND,
        "server_error": ErrorKind.SERVER,
        "max_output_tokens": ErrorKind.UNKNOWN,
        "unknown": ErrorKind.UNKNOWN,
    }
)
#: Error categories whose message text may name a plan or spend limit (errors.md "Usage limits").
_LIMIT_TEXT_ERRORS = frozenset({"rate_limit", "billing_error", "unknown"})
_HIT_LIMIT_RE = re.compile(r"you've hit your [^\n]*?limit")

#: Known stderr lines (errors.md). Checked in order; the first match wins per line.
_STDERR_RULES: tuple[tuple[re.Pattern[str], ErrorKind, int | None], ...] = (
    # First: an "update required" line may also name the login or the API (§4.7).
    (UPGRADE_REQUIRED_RE, ErrorKind.UPGRADE_REQUIRED, None),
    (
        re.compile(
            r"failed to authenticate|oauth token revoked|oauth access token has expired|not logged in"
            r"|please run /login|invalid api key|login expired|could not resolve authentication method"
            r"|authentication required|your account is on hold|organization has been disabled",
            re.I,
        ),
        ErrorKind.AUTH,
        None,
    ),
    (
        # Spend caps and prepaid credit; "usage limit" is the usage-based billing wording
        # of "spend limit" (errors.md "You've hit your monthly spend limit").
        re.compile(
            r"credit balance (?:is )?too low|spend limit|shared budget|usage credits required"
            r"|you['’]ve hit your [^\n]*?usage limit",
            re.I,
        ),
        ErrorKind.BILLING,
        None,
    ),
    # Plan windows: session, weekly, Opus, Sonnet (errors.md "You've hit your session limit").
    (re.compile(r"you['’]ve hit your [^\n]*?limit", re.I), ErrorKind.QUOTA, None),
    (re.compile(r"server is temporarily limiting requests", re.I), ErrorKind.RATE_LIMIT, None),
    (re.compile(r"request rejected \(429\)", re.I), ErrorKind.RATE_LIMIT, 429),
    (re.compile(r"\b529\b[^\n]*overloaded|overloaded[^\n]*\b529\b", re.I), ErrorKind.OVERLOADED, 529),
    (re.compile(r"api error: 5\d\d|server error mid-response", re.I), ErrorKind.SERVER, None),
    (
        re.compile(
            r"unable to connect to (?:api|anthropic services)|econnrefused|enotfound|request timed out"
            r"|socket is closed|no response from api|connection lost mid-response",
            re.I,
        ),
        ErrorKind.NETWORK,
        None,
    ),
    (
        re.compile(
            r"is not a recognized model id|there['’]s an issue with the selected model"
            r"|\bmodel\b[^\n]{0,80}\bnot found",
            re.I,
        ),
        ErrorKind.MODEL_NOT_FOUND,
        None,
    ),
    (
        re.compile(r"can['’]t help with this|safeguards flagged|usage policy", re.I),
        ErrorKind.CONTENT_BLOCKED,
        None,
    ),
    # The CLI rejected our argv: harness drift (§5 "플래그 거부").
    (OPTION_REJECTED_RE, ErrorKind.HARNESS, None),
    # The CLI overrode a mode someone asked for (PERMISSION_MODE): orch asks for none.
    (MODE_FORCED_RE, ErrorKind.HARNESS, None),
)
_HTTP_STATUS_RE = re.compile(r"api error: (\d{3})", re.I)
_STDERR_MESSAGE_MAX = 500
#: ``system/informational`` tag: settings did not load or were skipped (SDK
#: ``SDKInformationalMessage``). Our --settings not in effect is harness drift (§1.3, §7.2).
SETTINGS_NOT_IN_EFFECT_TAG = "settings_not_in_effect"


class ClaudeAdapter:
    """WorkerAdapter for Claude Code (R0, R1, commander)."""

    harness: ClassVar[str] = HARNESS
    capability: ClassVar[Capability] = CAPABILITY

    def __init__(
        self,
        *,
        safe_mode_roles: Iterable[Role] = DEFAULT_SAFE_MODE_ROLES,
        protected_dirs: Sequence[Path] | None = None,
        secret_paths: Sequence[Path] = (),
        user_home: Path | None = None,
    ) -> None:
        """``protected_dirs``: control and state dirs workers must not read (§19.1).

        Default: ``~/.config/agent-orchestrator`` and ``~/.local/state/agent-orchestrator``
        under the manager's own home. Each launch's ``state_dir`` is added to them.

        ``secret_paths``: the person's credential files and dirs (absolute,
        ``base.home_secret_paths()``), denied to the file tools of R0/R1 and to
        R1's sandboxed commands, which can otherwise read the whole disk.

        ``user_home``: the person's real home (default ``Path.home()``). R1's sandboxed
        commands may not read it, apart from the attempt's own paths and the tool dirs of
        ``base.home_toolchain_paths`` (P1a-DEFAULT, §6.3: a worker holds one credential).
        """
        self.safe_mode_roles = frozenset(Role(r) for r in safe_mode_roles)
        if protected_dirs is None:
            home = Path.home()
            protected_dirs = (
                home / ".config" / "agent-orchestrator",
                home / ".local" / "state" / "agent-orchestrator",
            )
        self.protected_dirs = tuple(Path(os.path.abspath(p)) for p in protected_dirs)
        self.secret_paths = tuple(Path(os.path.abspath(p)) for p in secret_paths)
        self.user_home = Path(os.path.abspath(user_home or Path.home()))

    # ----------------------------------------------------------------------- build

    def build_launch(self, spec: LaunchSpec) -> Launch:
        role = Role(spec.role)
        if not spec.model or not spec.model.strip():
            raise ValueError("model must be explicit (§7.2)")
        env_key = CREDENTIAL_ENV.get(spec.credential.kind)
        if env_key is None:
            raise ValueError(f"credential kind {spec.credential.kind!r} is not usable by claude")
        if not spec.credential.value:
            raise ValueError("credential has no value")
        if spec.effort is not None and spec.effort not in EFFORT_LEVELS:
            raise ValueError(f"effort {spec.effort!r} not in {sorted(EFFORT_LEVELS)}")

        commander = role is Role.COMMANDER
        stream = commander or spec.stream_input
        if commander:
            if set(spec.mcp_servers) != {"orch"}:
                raise ValueError("commander gets exactly the orch MCP server (§16.8)")
            if not spec.tools:
                raise ValueError("commander needs its full MCP tool names in spec.tools")
            if spec.prompt is not None or spec.json_schema is not None:
                raise ValueError("commander input is stream-json only")
        elif not stream and spec.prompt is None:
            raise ValueError("worker needs a prompt or stream_input")
        elif stream and spec.prompt is not None:
            raise ValueError("prompt and stream_input are exclusive")
        if role is Role.R0 and spec.tools is not None and not set(spec.tools) <= set(R0_TOOLS):
            raise ValueError(f"R0 is read-only: tools must be within {R0_TOOLS} (§7.1)")
        if spec.write_deny and role is not Role.R1:
            raise ValueError("write_deny is for R1, the only role with file write tools (DN-33)")

        state = Path(spec.state_dir)
        settings_path = state / SETTINGS_FILE
        mcp_path = state / MCP_FILE
        mode = PERMISSION_MODE[role]
        builtin_tools: tuple[str, ...] = () if commander else tuple(spec.tools or self._default_tools(role))

        argv: list[str] = [spec.exe, "-p"]
        if stream:
            argv += ["--input-format", "stream-json"]
        argv += ["--output-format", "stream-json", "--verbose"]
        if commander:
            # Delivery acks for stdin events; compaction above the 80k replacement point (§16.8).
            argv += ["--replay-user-messages", "--autocompact", "100000"]
        argv += ["--model", spec.model]
        if spec.effort is not None:
            argv += ["--effort", spec.effort]
        # No --permission-mode: the scrub starts every session in "default" anyway and the
        # flag only adds a stderr warning (PERMISSION_MODE).
        argv += ["--permission-prompts", "none"]
        if role in (Role.R0, Role.COMMANDER):
            argv.append("--restricted")
        argv += ["--tools", ",".join(builtin_tools)]
        if commander:
            argv += ["--disallowedTools", " ".join(COMMANDER_DISALLOWED)]
        argv += ["--strict-mcp-config", "--mcp-config", str(mcp_path)]
        # --restricted ignores user/project/local settings files, so manager settings go
        # through --settings (§7.2, §16.8). --setting-sources user keeps the workdir's
        # .claude/settings*.json (repo content, which may carry an env block or hooks
        # applied at -p startup, settings-reference.md "env") out of R1 too. "user" is the
        # per-attempt CLAUDE_CONFIG_DIR, which the manager leaves without a settings file.
        argv += ["--settings", str(settings_path), "--setting-sources", "user"]
        argv.append("--exclude-dynamic-system-prompt-sections")
        if role in self.safe_mode_roles:
            argv.append("--safe-mode")
        if spec.json_schema is not None:
            argv += ["--json-schema", _schema_arg(spec.json_schema)]
        if spec.prompt is not None:
            # "--" ends option parsing: --tools/--mcp-config are variadic.
            argv += ["--", spec.prompt]

        settings = self._settings(role, spec, mode)
        mcp = {"mcpServers": {name: dict(cfg) for name, cfg in spec.mcp_servers.items()}}

        env = envbuild.base_worker_env(
            source_env=spec.source_env,
            home=spec.home,
            tmpdir=spec.tmpdir,
            git_config_global=spec.git_config_global,
        )
        env.update(
            {
                "CLAUDE_CONFIG_DIR": str(state / CONFIG_DIR),
                env_key: spec.credential.value,
                "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB": "1",
                "ENABLE_CLAUDEAI_MCP_SERVERS": "false",  # claude.ai connectors off (§7.2)
                # A refused start (e.g. sandbox_required_unavailable) also ends with a
                # result line naming the reason, not only stderr (env-vars.md, SDK
                # "startup_failure_reason").
                "CLAUDE_CODE_STARTUP_FAILURE_RESULTS": "1",
            }
        )
        env.update(CAPABILITY.autoupdate_env)
        env.update(INSTRUCTIONS_OFF_ENV)
        if commander:
            env.update(COMMANDER_ENV)
        env = envbuild.finalize(env)

        files = {
            settings_path: json.dumps(settings, indent=2, sort_keys=True) + "\n",
            mcp_path: json.dumps(mcp, indent=2, sort_keys=True) + "\n",
        }
        expected_tools = frozenset(spec.tools or ()) if commander else frozenset(builtin_tools)
        return Launch(
            argv=tuple(argv),
            env=env,
            cwd=Path(spec.workdir),
            files=files,
            stdin="pipe" if stream else "devnull",
            expected_tools=expected_tools,
            expected_mcp=frozenset(spec.mcp_servers),
            expected_auth_sources=AUTH_SOURCES[spec.credential.kind],
            watched_files=(settings_path, mcp_path),
            role=role,
            allowed_cli_versions=frozenset(spec.allowed_cli_versions),
            write_deny=tuple(spec.write_deny),
        )

    @staticmethod
    def _default_tools(role: Role) -> tuple[str, ...]:
        return R0_TOOLS if role is Role.R0 else R1_TOOLS

    def _settings(self, role: Role, spec: LaunchSpec, mode: str) -> dict[str, Any]:
        """Manager settings for ``--settings``. Only documented keys (settings-reference.md)."""
        perms: dict[str, Any] = {"defaultMode": mode, "disableBypassPermissionsMode": "disable"}
        settings: dict[str, Any] = {"disableClaudeAiConnectors": True, "permissions": perms}
        if role is Role.COMMANDER:
            perms["allow"] = sorted(spec.tools or ())
            perms["deny"] = sorted(COMMANDER_FORBIDDEN_TOOLS & _DOCUMENTED_TOOLS)
            return _merge(settings, spec.extra_settings)

        workdir = Path(os.path.abspath(spec.workdir))
        protected = self._protected_for(spec)
        deny: list[str] = []
        for d in protected:
            # Deny rules beat allow rules, so a dir that holds the workdir (the local
            # worktrees/<attempt_id>/ under the state dir, §19.1) gets no blanket rule.
            # File reads outside the working directories prompt in "default" and
            # --permission-prompts none denies them. P0-CONFIRM in the conformance run.
            if not _inside(workdir, d):
                deny.append(f"Read(/{d}/**)")  # "//abs/path" form for absolute paths
        # §7.1: file tools never touch .git. A Read deny also blocks Edit/Write there
        # (tools-reference.md); Edit rules are listed too to make the intent explicit.
        deny += ["Read(**/.git)", "Read(**/.git/**)", "Edit(**/.git)", "Edit(**/.git/**)"]
        for p in self.secret_paths:
            if not _inside(workdir, p):
                deny += [f"Read(/{p})", f"Read(/{p}/**)"]
        perms["deny"] = deny

        if role is Role.R1:
            # CLAUDE_CODE_SUBPROCESS_ENV_SCRUB turns sandbox auto-allow off
            # (settings-reference.md sandbox.autoAllowBashIfSandboxed), so Bash needs an
            # allow rule. Every command still runs sandboxed: allowUnsandboxedCommands=false.
            # File edits inside the workdir need one too in "default" (PERMISSION_MODE).
            perms["allow"] = ["Bash", *workdir_edit_rules(workdir)]
            # DN-33: what the card may not write, refused before the allow rule above is read.
            perms["deny"] = [*deny, *write_deny_rules(workdir, spec.write_deny)]
            perms["blockWritesOutsideWorkingDirectories"] = True
            reopen = [str(workdir), str(spec.tmpdir), str(spec.home), str(spec.git_config_global)]
            denied = [*protected, *(p for p in self.secret_paths if not _inside(workdir, p))]
            # The person's whole home is closed too (P1a-DEFAULT): no fixed secret list is
            # complete. The narrower path wins in the sandbox (sandboxing.md overlap table),
            # so reopen still opens the attempt's paths and the secret paths stay denied.
            homes = [] if _inside(self.user_home, workdir) else [self.user_home]
            if homes and (real := Path(os.path.realpath(self.user_home))) != self.user_home:
                homes.append(real)
            if homes:
                path_env = spec.source_env.get("PATH", "")
                reopen += [str(p) for p in home_toolchain_paths(self.user_home, path_env, denied=denied)]
            settings["sandbox"] = {
                "enabled": True,
                "failIfUnavailable": True,
                "allowUnsandboxedCommands": False,
                "filesystem": {
                    "allowWrite": [str(workdir), str(spec.tmpdir)],
                    "denyRead": [str(d) for d in [*denied, *homes]],
                    # Re-opens the attempt's own paths inside a denied dir (§19.1 exception).
                    "allowRead": reopen,
                },
            }
        return _merge(settings, spec.extra_settings)

    def _protected_for(self, spec: LaunchSpec) -> list[Path]:
        out: list[Path] = []
        for d in (*self.protected_dirs, Path(os.path.abspath(spec.state_dir))):
            if d not in out:
                out.append(d)
        return out

    # ----------------------------------------------------------------------- precheck

    def precheck(self, launch: Launch) -> list[Problem]:
        """Refuse a launch whose argv, env or files break the role's locks (§6.3, §7.2, §16.8).

        The expected locks come from ``launch.role``. A hand-built Launch without a
        role gets only the role-free checks, plus the sandbox check when Bash is listed.
        """
        problems: list[Problem] = []
        argv = list(launch.argv)
        env = dict(launch.env)
        role = launch.role

        for tok in argv:
            if tok == "--":  # the prompt follows; it is not a flag
                break
            name = tok.split("=", 1)[0] if tok.startswith("--") else tok
            if name == "--bare":
                problems.append(Problem(code=pc.FLAG_BARE, detail="--bare skips the setup-token (§1.18)"))
            elif name in RESUME_FLAGS:
                problems.append(Problem(code=pc.FLAG_RESUME, detail=name))
            elif name in BYPASS_FLAGS:
                problems.append(Problem(code=pc.FLAG_BYPASS_PERMISSIONS, detail=name))
            elif name in ALLOW_WIDENING_FLAGS:
                problems.append(Problem(code=pc.FORBIDDEN_FLAG, detail=name))
        if _flag_value(argv, "--permission-mode") == "bypassPermissions":
            problems.append(
                Problem(code=pc.FLAG_BYPASS_PERMISSIONS, detail="--permission-mode bypassPermissions")
            )
        if "-p" not in argv and "--print" not in argv:
            problems.append(Problem(code=pc.FLAG_PRINT_MISSING))
        if "--strict-mcp-config" not in argv:
            problems.append(Problem(code=pc.FLAG_STRICT_MCP_MISSING))
        tools_value = _flag_value(argv, "--tools")
        tools = _split_tools(tools_value)
        if role is not None:
            problems += _role_problems(role, launch, argv, tools_value, tools)

        creds = sorted(k for k in CREDENTIAL_KEYS if k in env)
        if len(creds) > 1:
            problems.append(Problem(code=pc.MULTIPLE_CREDENTIALS, detail=",".join(creds)))
        elif not creds:
            problems.append(Problem(code=pc.NO_CREDENTIAL))
        api_route = "ANTHROPIC_API_KEY" in creds and "CLAUDE_CODE_OAUTH_TOKEN" not in creds
        forbidden = API_ROUTE_FORBIDDEN_ENV if api_route else SUBSCRIPTION_FORBIDDEN_ENV
        for key in sorted(env):
            if key in forbidden or key.startswith(PROVIDER_SWITCH_PREFIX):
                problems.append(Problem(code=pc.ENV_FORBIDDEN_KEY, detail=key))  # name only, never the value
        if "CLAUDE_CODE_RETRY_WATCHDOG" in env:
            problems.append(Problem(code=pc.ENV_RETRY_WATCHDOG, detail="the manager waits for resets (§7.2)"))
        if env.get("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB") != "1":
            problems.append(Problem(code=pc.ENV_SCRUB_OFF))
        for key, value in CAPABILITY.autoupdate_env.items():
            if env.get(key) != value:
                problems.append(Problem(code=pc.AUTOUPDATER_ENABLED, detail=key))
        for key, value in INSTRUCTIONS_OFF_ENV.items():
            if env.get(key) != value:
                problems.append(Problem(code=pc.ENV_INSTRUCTIONS_ON, detail=key))
        config_dir = env.get("CLAUDE_CONFIG_DIR")
        if not config_dir:
            problems.append(Problem(code=pc.CONFIG_DIR_MISSING))
        elif _inside(Path(config_dir), launch.cwd):
            problems.append(Problem(code=pc.CONFIG_DIR_INSIDE_WORKDIR, detail=config_dir))

        for path in launch.files:
            if _inside(Path(path), launch.cwd):
                problems.append(Problem(code=pc.FILE_INSIDE_WORKDIR, detail=str(path)))
        files = {Path(p): text for p, text in launch.files.items()}
        settings_text: str | None = None
        for flag in ("--settings", "--mcp-config"):
            value = _flag_value(argv, flag)
            if value is None:
                problems.append(Problem(code=pc.FLAG_MISSING, detail=flag))
            elif Path(value) not in files:
                problems.append(Problem(code=pc.FILE_NOT_MANAGED, detail=f"{flag} {value}"))
            elif flag == "--settings":
                settings_text = files[Path(value)]
        if settings_text is not None:
            # R1 always runs sandboxed (§7.2); any launch that lists Bash does too.
            needs_sandbox = role is Role.R1 or "Bash" in tools
            problems += _settings_problems(settings_text, needs_sandbox=needs_sandbox)
        return problems

    # ----------------------------------------------------------------------- parsing

    def parse_stdout_line(self, line: str) -> list[Event]:
        """One stream-json line -> normalized events. Never raises."""
        stripped = line.strip()
        if not stripped:
            return []
        try:
            obj = json.loads(stripped)
        except (ValueError, RecursionError):
            return [Unknown(harness=HARNESS, raw=line)]
        try:
            return self._parse_obj(obj)
        except Exception:  # vendor input must never crash the reader
            return [Unknown(harness=HARNESS, raw=obj)]

    def _parse_obj(self, obj: Any) -> list[Event]:
        if not isinstance(obj, dict):
            return [Unknown(harness=HARNESS, raw=obj)]
        kind = obj.get("type")
        if kind == "system":
            return _parse_system(obj)
        if kind == "assistant":
            return _parse_assistant(obj)
        if kind == "user":
            return _parse_user(obj)
        if kind == "result":
            return _parse_result_events(obj)
        if kind == "rate_limit_event":
            return _parse_rate_limit(obj)
        return [Unknown(harness=HARNESS, raw=obj)]

    def parse_stderr(self, text: str) -> list[Event]:
        """Known error lines only (errors.md). Other stderr lines are not events."""
        events: list[Event] = []
        for raw_line in (text or "").splitlines():
            line = raw_line.strip()
            if not line:
                continue
            for pattern, kind, status in _STDERR_RULES:
                if pattern.search(line):
                    if status is None:
                        m = _HTTP_STATUS_RE.search(line)
                        status = int(m[1]) if m else None
                    if kind is ErrorKind.SERVER and status == 529:
                        kind = ErrorKind.OVERLOADED
                    events.append(
                        Error(
                            harness=HARNESS,
                            kind=kind,
                            source="stderr",
                            http_status=status,
                            message=line[:_STDERR_MESSAGE_MAX],
                            raw=raw_line,
                        )
                    )
                    break
        return events

    # ----------------------------------------------------------------------- init check

    def check_init(self, init: Init, launch: Launch) -> list[Problem]:
        """Compare system/init with the launch. Each Problem means harness_drift (§7.2).

        The commander lock and the permission mode come from ``launch.role``. Only a
        hand-built Launch without a role falls back to argv: ``--replay-user-messages``
        marks the commander, the mode comes from the flag or the settings file.
        """
        problems: list[Problem] = []
        tools = frozenset(init.tools)
        role = launch.role
        commander = role is Role.COMMANDER if role is not None else "--replay-user-messages" in launch.argv

        if launch.expected_tools is not None:
            optional = JSON_SCHEMA_TOOLS if "--json-schema" in launch.argv else frozenset()
            extra = tools - launch.expected_tools - optional
            missing = launch.expected_tools - tools
            if extra or missing:
                problems.append(
                    Problem(code=pc.TOOLS_MISMATCH, detail=f"extra={sorted(extra)} missing={sorted(missing)}")
                )
        if commander:
            allowed_prefixes = tuple(f"mcp__{name}__" for name in launch.expected_mcp)
            bad = sorted(
                t
                for t in tools
                if t in COMMANDER_FORBIDDEN_TOOLS or not (allowed_prefixes and t.startswith(allowed_prefixes))
            )
            if bad:
                problems.append(Problem(code=pc.COMMANDER_FORBIDDEN_TOOL, detail=",".join(bad)))

        status = {s.name: s.status for s in init.mcp_servers}
        extra_mcp = sorted(set(status) - launch.expected_mcp)
        if extra_mcp:
            problems.append(Problem(code=pc.MCP_NOT_ALLOWED, detail=",".join(extra_mcp)))
        for name in sorted(launch.expected_mcp):
            if status.get(name) != "connected":
                problems.append(Problem(code=pc.MCP_NOT_CONNECTED, detail=f"{name}: {status.get(name)}"))

        if launch.expected_auth_sources is not None and init.auth_source not in launch.expected_auth_sources:
            problems.append(
                Problem(code=pc.AUTH_SOURCE_MISMATCH, detail=f"apiKeySource={init.auth_source!r}")
            )

        expected_mode = PERMISSION_MODE[role] if role is not None else _expected_mode(launch)
        if expected_mode is not None and init.permission_mode != expected_mode:
            problems.append(
                Problem(
                    code=pc.PERMISSION_MODE_MISMATCH,
                    detail=f"init={init.permission_mode!r} expected={expected_mode!r}"
                    " (the scrub starts every session in 'default', PERMISSION_MODE)",
                )
            )
        # The settings canary under the scrub (PERMISSION_MODE): a launch that runs Bash
        # gets its sandbox only from the --settings file. 2.1.337 refuses to start when that
        # file fails validation (sandbox_required_unavailable) and reports
        # sandbox_enabled=true in every R1 init of the first paid run; false means the file
        # is not in effect. Absent or "unknown" (an internal field) proves nothing.
        needs_sandbox = role is Role.R1 or "Bash" in (launch.expected_tools or ())
        if needs_sandbox and init.sandbox in SANDBOX_OFF_STATES:
            problems.append(
                Problem(
                    code=pc.SANDBOX_UNAVAILABLE,
                    detail=f"init sandbox={init.sandbox}: the --settings sandbox is not in effect",
                )
            )

        if init.cwd is None or not _same_path(init.cwd, launch.cwd):
            problems.append(
                Problem(code=pc.CWD_MISMATCH, detail=f"init={init.cwd!r} launch={str(launch.cwd)!r}")
            )

        # A version orch followed after its free checks (``orch.cliver``, owner decision 3)
        # arrives in ``launch.allowed_cli_versions`` and passes too.
        if not init.cli_version:
            problems.append(Problem(code=pc.CLI_VERSION_MISSING))
        elif not version_allowed(init.cli_version, CAPABILITY.tested_versions, launch.allowed_cli_versions):
            problems.append(Problem(code=pc.CLI_VERSION_UNTESTED, detail=init.cli_version))
        return problems

    # ----------------------------------------------------------------------- stdin

    def encode_user_message(self, text: str) -> str:
        """One ``--input-format stream-json`` line WITHOUT the trailing newline.

        ``proc.Running.send_line`` adds the newline (WorkerAdapter contract).

        Shape: SDK ``SDKUserMessage``. ``client_composed`` makes Claude Code take the
        text as written (no ``@path`` expansion, no ``/command``). ``uuid`` lets the
        manager match the ``--replay-user-messages`` ack and ``result.user_message_uuid``.
        """
        message = {
            "type": "user",
            "message": {"role": "user", "content": text},
            "parent_tool_use_id": None,
            "uuid": str(uuid.uuid4()),
            "client_composed": True,
        }
        return json.dumps(message, ensure_ascii=False, separators=(",", ":"))


# --------------------------------------------------------------------------- stream parsing


def _parse_system(obj: dict[str, Any]) -> list[Event]:
    subtype = obj.get("subtype")
    if subtype == "init":
        servers = tuple(
            McpServer(name=str(s["name"]), status=_str(s.get("status")))
            for s in _list(obj.get("mcp_servers"))
            if isinstance(s, dict) and s.get("name")
        )
        return [
            Init(
                harness=HARNESS,
                raw=obj,
                session_id=_str(obj.get("session_id")),
                cli_version=_str(obj.get("claude_code_version")),
                model=_str(obj.get("model")),
                permission_mode=_str(obj.get("permissionMode")),
                tools=tuple(str(t) for t in _list(obj.get("tools")) if isinstance(t, str)),
                mcp_servers=servers,
                auth_source=_str(obj.get("apiKeySource")),
                cwd=_str(obj.get("cwd")),
                slash_commands=tuple(str(c) for c in _list(obj.get("slash_commands")) if isinstance(c, str)),
                sandbox=_sandbox_state(obj.get("sandbox_enabled")),
            )
        ]
    if subtype == "api_retry":  # headless.md "Handle API retries"
        status = _int(obj.get("error_status"))
        return [
            ApiRetry(
                harness=HARNESS,
                raw=obj,
                attempt=_int(obj.get("attempt")),
                max_retries=_int(obj.get("max_retries")),
                delay_ms=_int(obj.get("retry_delay_ms")),
                http_status=status,
                error_kind=_api_error_kind(obj.get("error"), status, no_response="no_response" in obj),
            )
        ]
    if subtype == "compact_boundary":  # SDKCompactBoundaryMessage
        meta = obj.get("compact_metadata")
        meta = meta if isinstance(meta, dict) else {}
        return [
            Compaction(
                harness=HARNESS,
                raw=obj,
                trigger=_str(meta.get("trigger")),
                pre_tokens=_int(meta.get("pre_tokens")),
            )
        ]
    if subtype == "model_refusal_no_fallback":  # the model refused and nothing retried (§4.4 policy)
        model = _str(obj.get("original_model")) or "?"
        return [
            Error(
                harness=HARNESS,
                raw=obj,
                kind=ErrorKind.CONTENT_BLOCKED,
                source="stream",
                message=f"refusal by {model}",
            )
        ]
    if subtype == "informational" and obj.get("tag") == SETTINGS_NOT_IN_EFFECT_TAG:
        # P0-CONFIRM: the `content` wording with a broken --settings file, and that the
        # notice stays silent for sources left out on purpose (--setting-sources user,
        # --restricted); if it fires on every run, every run would read as drift.
        content = _str(obj.get("content"))
        message = SETTINGS_NOT_IN_EFFECT_TAG + (f": {content}" if content else "")
        return [
            Error(
                harness=HARNESS,
                raw=obj,
                kind=ErrorKind.HARNESS,
                source="stream",
                message=message[:_STDERR_MESSAGE_MAX],
            )
        ]
    # permission_denied, other informational notices, hooks, tasks, ...
    return [Unknown(harness=HARNESS, raw=obj)]


def _parse_assistant(obj: dict[str, Any]) -> list[Event]:
    message = obj.get("message")
    message = message if isinstance(message, dict) else {}
    content = message.get("content")
    blocks: list[Any] = (
        content
        if isinstance(content, list)
        else ([{"type": "text", "text": content}] if isinstance(content, str) else [])
    )
    texts = [
        b["text"]
        for b in blocks
        if isinstance(b, dict) and b.get("type") == "text" and isinstance(b.get("text"), str)
    ]

    error = obj.get("error")
    if isinstance(error, str) and error:
        text = " ".join(texts).strip()
        kind = _api_error_kind(error, None)
        if error in _LIMIT_TEXT_ERRORS:
            kind = _limit_text_kind(text) or kind
        return [Error(harness=HARNESS, raw=obj, kind=kind, source="stream", message=text or error)]

    events: list[Event] = []
    for block in blocks:
        btype = block.get("type") if isinstance(block, dict) else None
        if btype == "text" and isinstance(block.get("text"), str):
            events.append(Text(harness=HARNESS, raw=obj, text=block["text"]))
        elif btype in ("tool_use", "server_tool_use") and block.get("name"):
            events.append(
                ToolUse(
                    harness=HARNESS,
                    raw=obj,
                    id=_str(block.get("id")),
                    name=str(block["name"]),
                    input=block.get("input"),
                )
            )
        elif btype in ("thinking", "redacted_thinking"):
            continue
        else:
            events.append(Unknown(harness=HARNESS, raw=block))
    if message.get("stop_reason") == "refusal":
        events.append(
            Error(
                harness=HARNESS,
                raw=obj,
                kind=ErrorKind.CONTENT_BLOCKED,
                source="stream",
                message="stop_reason=refusal",
            )
        )
    return events


def _parse_user(obj: dict[str, Any]) -> list[Event]:
    message = obj.get("message")
    content = message.get("content") if isinstance(message, dict) else None
    events: list[Event] = [
        ToolResult(
            harness=HARNESS,
            raw=obj,
            tool_use_id=_str(b.get("tool_use_id")),
            is_error=b.get("is_error") is True,
        )
        for b in _list(content)
        if isinstance(b, dict) and b.get("type") == "tool_result"
    ]
    # A replayed prompt (--replay-user-messages) or plain user text: kept as Unknown.
    return events or [Unknown(harness=HARNESS, raw=obj)]


def _parse_result_events(obj: dict[str, Any]) -> list[Event]:
    """The Result, preceded by a HARNESS error when Claude Code refused to start.

    ``startup_failure_reason`` is set only on the result written before exiting on
    a known startup failure, e.g. ``sandbox_required_unavailable`` under
    ``failIfUnavailable`` (SDK result docs; CLAUDE_CODE_STARTUP_FAILURE_RESULTS=1).
    """
    result = _parse_result(obj)
    reason = obj.get("startup_failure_reason")
    if not isinstance(reason, str) or not reason:
        return [result]
    error = Error(
        harness=HARNESS,
        raw=obj,
        kind=ErrorKind.HARNESS,
        source="stream",
        message=f"startup_failure_reason={reason}" + (f": {result.text}" if result.text else ""),
    )
    return [error, result]


def _parse_result(obj: dict[str, Any]) -> Result:
    subtype = _str(obj.get("subtype"))
    is_error = obj["is_error"] is True if isinstance(obj.get("is_error"), bool) else subtype != "success"
    model_usage = obj.get("modelUsage")
    model_usage = model_usage if isinstance(model_usage, dict) else {}
    text = obj.get("result")
    if not isinstance(text, str):
        errors = [e for e in _list(obj.get("errors")) if isinstance(e, str)]
        text = "; ".join(errors) if errors else None
    return Result(
        harness=HARNESS,
        raw=obj,
        is_error=is_error,
        subtype=subtype,
        num_turns=_int(obj.get("num_turns")),
        usage=_usage_from_model_usage(model_usage) or _usage_from_api(obj.get("usage")),
        served_models=tuple(k for k in model_usage if isinstance(k, str)),
        cost_usd=_float(obj.get("total_cost_usd")),
        denials=tuple(_list(obj.get("permission_denials"))),
        text=text,
        structured=obj.get("structured_output"),
    )


def _parse_rate_limit(obj: dict[str, Any]) -> list[Event]:
    """SDK ``SDKRateLimitEvent``. ``rateLimitType`` and ``isUsingOverage`` are not in the
    SDK type: read when present. P0-CONFIRM both in a real -p run (§12, §14 P0)."""
    info = obj.get("rate_limit_info")
    info = info if isinstance(info, dict) else {}
    window_info = _unified_window(info)
    raw_status = info.get("status")
    known = {s.value for s in RateStatus}
    status = (
        RateStatus(raw_status) if isinstance(raw_status, str) and raw_status in known else RateStatus.UNKNOWN
    )
    events: list[Event] = [
        RateLimit(
            harness=HARNESS,
            raw=obj,
            status=status,
            window=_str(info.get("rateLimitType")),
            resets_at=_epoch_seconds(info.get("resetsAt", window_info.get("resetsAt"))),
            utilization=_fraction(info.get("utilization", window_info.get("utilization"))),
            overage_enabled=_bool(info.get("overageEnabled")),
            using_overage=_bool(info.get("isUsingOverage")),
        )
    ]
    if info.get("errorCode") == "credits_required":
        # Included usage is used up and credits are needed to continue (§1.6).
        events.append(
            Error(
                harness=HARNESS,
                raw=obj,
                kind=ErrorKind.CREDITS_REQUIRED,
                source="stream",
                message="credits_required",
            )
        )
    return events


def _unified_window(info: Mapping[str, Any]) -> Mapping[str, Any]:
    """The window entry of ``unifiedWindows`` that ``rateLimitType`` names (2.1.337, the
    first paid P0 run: ``{"rateLimitType": "seven_day", "unifiedWindows": {"seven_day":
    {"utilization": 0.5, "resetsAt": ..., "status": "allowed"}}}``, values redacted), or
    the only entry when there is one. Top-level values win (the SDK type has them there)."""
    windows = info.get("unifiedWindows")
    if not isinstance(windows, dict) or not windows:
        return {}
    name = info.get("rateLimitType")
    entry = windows.get(name) if isinstance(name, str) else None
    if entry is None and len(windows) == 1:
        entry = next(iter(windows.values()))
    return entry if isinstance(entry, dict) else {}


def _api_error_kind(error: Any, status: int | None, *, no_response: bool = False) -> ErrorKind:
    kind = _API_ERROR_KINDS.get(error, ErrorKind.UNKNOWN) if isinstance(error, str) else ErrorKind.UNKNOWN
    if kind is ErrorKind.UNKNOWN:
        if status == 429:
            return ErrorKind.RATE_LIMIT
        if status == 529:
            return ErrorKind.OVERLOADED
        if status is not None and 500 <= status < 600:
            return ErrorKind.SERVER
        if status is None and no_response:
            return ErrorKind.NETWORK
    return kind


def _limit_text_kind(text: str) -> ErrorKind | None:
    """Plan limit vs spend limit from the message text (errors.md "Usage limits")."""
    low = text.lower().replace("’", "'")
    if any(k in low for k in ("spend limit", "usage limit", "shared budget", "credit balance")):
        return ErrorKind.BILLING
    if _HIT_LIMIT_RE.search(low):
        return ErrorKind.QUOTA
    return None


def _usage_from_model_usage(model_usage: Mapping[str, Any]) -> Usage | None:
    """Sum of SDK ``ModelUsage`` rows: covers subagents and compaction too (SDK result docs)."""
    rows = [r for r in model_usage.values() if isinstance(r, dict)]
    if not rows:
        return None
    return Usage(
        input_tokens=sum(_int(r.get("inputTokens")) or 0 for r in rows),
        output_tokens=sum(_int(r.get("outputTokens")) or 0 for r in rows),
        cache_read_tokens=sum(_int(r.get("cacheReadInputTokens")) or 0 for r in rows),
        cache_write_tokens=sum(_int(r.get("cacheCreationInputTokens")) or 0 for r in rows),
    )


def _usage_from_api(usage: Any) -> Usage | None:
    """Fallback: Anthropic API ``usage`` (main loop only)."""
    if not isinstance(usage, dict):
        return None
    return Usage(
        input_tokens=_int(usage.get("input_tokens")) or 0,
        output_tokens=_int(usage.get("output_tokens")) or 0,
        cache_read_tokens=_int(usage.get("cache_read_input_tokens")) or 0,
        cache_write_tokens=_int(usage.get("cache_creation_input_tokens")) or 0,
    )


# --------------------------------------------------------------------------- small helpers

#: Built-in tool names from tools-reference.md, used for commander deny rules so the
#: settings file holds no unknown names.
_DOCUMENTED_TOOLS = frozenset(
    {
        "Agent",
        "Bash",
        "CronCreate",
        "CronDelete",
        "Edit",
        "EnterWorktree",
        "ListAgents",
        "Monitor",
        "NotebookEdit",
        "PowerShell",
        "REPL",
        "RemoteTrigger",
        "SendMessage",
        "Skill",
        "WebFetch",
        "WebSearch",
        "Workflow",
        "Write",
    }
)


def _schema_arg(schema: str) -> str:
    """``--json-schema`` takes the schema text. A file path is read here.

    P0-CONFIRM: whether the flag also accepts a path; inline JSON is always passed.
    """
    text = schema.strip()
    if not text.startswith(("{", "[")):
        try:
            text = Path(text).read_text(encoding="utf-8")
        except OSError as exc:
            raise ValueError("json_schema is neither JSON text nor a readable file") from exc
    try:
        obj = json.loads(text)
    except ValueError as exc:
        raise ValueError("json_schema is not valid JSON") from exc
    if not isinstance(obj, dict):
        raise ValueError("json_schema must be a JSON object")
    return json.dumps(obj, separators=(",", ":"), sort_keys=True)


def _merge(base: dict[str, Any], extra: Mapping[str, Any]) -> dict[str, Any]:
    """Deep merge: dicts recurse, lists append new items, scalars from ``extra`` win.

    ``precheck`` re-validates the result, so extra settings cannot turn a lock off unseen.
    """
    out = dict(base)
    for key, value in extra.items():
        cur = out.get(key)
        if isinstance(cur, dict) and isinstance(value, Mapping):
            out[key] = _merge(cur, value)
        elif isinstance(cur, list) and isinstance(value, list | tuple):
            out[key] = cur + [v for v in value if v not in cur]
        else:
            out[key] = value
    return out


def _role_problems(
    role: Role, launch: Launch, argv: Sequence[str], tools_value: str | None, tools: set[str]
) -> list[Problem]:
    """Locks the role demands, whatever argv says (§7.1, §7.2, §16.8)."""
    problems: list[Problem] = []
    want = PERMISSION_MODE[role]
    # An unreadable settings file is reported by the file checks; only a readable
    # launch can be compared with the role.
    settings = _settings_obj(launch)
    readable = _flag_value(argv, "--permission-mode") is not None or settings is not None
    got = _expected_mode(launch)
    if readable and got != want:
        problems.append(
            Problem(code=pc.ROLE_MODE_MISMATCH, detail=f"{role.value} needs {want!r}, launch sets {got!r}")
        )
    # In "default" the allow rules are the lock (PERMISSION_MODE): nothing beyond the role's.
    perms = settings.get("permissions") if settings is not None else None
    allow = perms.get("allow") if isinstance(perms, dict) else None
    if allow is not None:
        # Not a list fails the CLI's schema: -p would ignore the whole file (§1.3).
        rules = allow if isinstance(allow, list) else [allow]
        extra = [r for r in rules if not isinstance(r, str) or r not in _role_allow(role, launch)]
        if extra or not isinstance(allow, list):
            problems.append(Problem(code=pc.ROLE_ALLOW_RULE, detail=f"{role.value}: {extra!r}"[:300]))
    if role is Role.R1 and launch.write_deny:
        problems += _write_deny_problems(launch, perms)
    if role in (Role.R0, Role.COMMANDER) and "--restricted" not in _options(argv):
        problems.append(Problem(code=pc.FLAG_RESTRICTED_MISSING, detail=role.value))
    if role is Role.R0 and (tools_value is None or not tools <= set(R0_TOOLS)):
        shown = "default set" if tools_value is None else ",".join(sorted(tools - set(R0_TOOLS)))
        problems.append(Problem(code=pc.R0_TOOLS_NOT_READ_ONLY, detail=shown))
    if role is Role.COMMANDER and (tools_value is None or tools):
        shown = "default set" if tools_value is None else ",".join(sorted(tools))
        problems.append(Problem(code=pc.COMMANDER_BUILTIN_TOOLS, detail=shown))
    return problems


def workdir_edit_rules(workdir: str | Path) -> list[str]:
    """Allow rules for file edits inside ``workdir`` (R1 in "default", PERMISSION_MODE).

    ``Edit(...)`` covers Edit, Write and NotebookEdit (tools-reference.md); "//" starts an
    absolute path. The resolved path is listed too when a link leads to the workdir (macOS
    /tmp, /var), so an edit the CLI resolves still matches.
    """
    path = Path(os.path.abspath(workdir))
    paths = dict.fromkeys((path, Path(os.path.realpath(path))))
    return [f"Edit(/{p}/**)" for p in paths]


def _role_allow(role: Role, launch: Launch) -> frozenset[str]:
    """The allow rules ``role`` may have (PERMISSION_MODE): R1 Bash and edits inside its
    workdir, the commander its own MCP tools, R0 none."""
    if role is Role.R1:
        return frozenset({"Bash", *workdir_edit_rules(launch.cwd)})
    if role is Role.COMMANDER:
        prefixes = tuple(f"mcp__{name}__" for name in launch.expected_mcp)
        tools = launch.expected_tools or frozenset()
        return frozenset(t for t in tools if prefixes and t.startswith(prefixes))
    return frozenset()


#: Characters a gitignore-style matcher may read as syntax inside a rule path (bracket
#: expressions, backslash escapes, brace and extglob groups) where the ``orch.protected``
#: dialect and a plain path mean the character itself. A deny rule puts ``?`` in their place:
#: it matches the character, and widens the rule only to paths of the same length that
#: differ there (DN-33, P1a-DEFAULT). That needs no escape syntax, whose support is
#: P0-CONFIRM. Parentheses too, so an unbalanced one cannot end ``Edit(...)`` early.
_RULE_SYNTAX = frozenset("[]\\(){}")
#: In the workdir part a ``*`` or ``?`` is a literal character as well.
_PATH_SYNTAX = _RULE_SYNTAX | {"*", "?"}


def write_deny_rules(workdir: str | Path, globs: Iterable[str]) -> list[str]:
    """Deny rules that keep the file tools of an R1 run in ``workdir`` from writing ``globs``
    (``LaunchSpec.write_deny``, DN-33).

    Each glob (``orch.protected`` dialect, repo-relative) becomes ``Edit(//<workdir>/<glob>)``
    under every spelling of the workdir a write may reach it by (``_rule_prefixes``).
    ``Edit(...)`` covers Edit, Write and NotebookEdit (tools-reference.md). Deny rules are
    read before allow rules (permissions.md: deny, then ask, then allow), so they win over
    R1's ``Edit(//<workdir>/**)``. Claude Code also adds the paths of Edit deny rules to the
    sandbox's ``denyWrite`` (settings-reference.md ``sandbox.filesystem``): on macOS, where
    sandbox paths take ``*``, ``?`` and ``**``, sandboxed commands may not write there
    either. P0-CONFIRM: whether the matcher folds case (a name typed in another case on a
    case-insensitive volume), and the wildcard forms the Linux sandbox takes.
    Raises ValueError on a glob that is not a clean repo-relative glob.
    """
    patterns = [_rule_glob(g) for g in globs]
    return [f"Edit(/{prefix}/{pattern})" for prefix in _rule_prefixes(workdir) for pattern in patterns]


def _rule_prefixes(workdir: str | Path) -> list[str]:
    """``workdir`` as given, after resolving links (macOS /tmp, a symlinked state root) and
    in the case the volume stores (``_disk_case``: a case-insensitive volume answers a path
    typed in another case), each in NFC and NFD (APFS keeps either form). Absolute, without
    a trailing slash, ``_PATH_SYNTAX`` characters as ``?``; each spelling once."""
    path = Path(os.path.abspath(workdir))
    forms = list(dict.fromkeys((path, Path(os.path.realpath(path)))))
    out: list[str] = []
    for form in dict.fromkeys([*forms, *(_disk_case(f) for f in forms)]):
        text = str(form)
        for spelled in (text, unicodedata.normalize("NFC", text), unicodedata.normalize("NFD", text)):
            prefix = "".join("?" if ch in _PATH_SYNTAX else ch for ch in spelled).rstrip("/")
            if prefix not in out:
                out.append(prefix)
    return out


def _disk_case(path: Path) -> Path:
    """``path`` with each existing component spelled as its directory lists it (found by
    casefolded NFC name when the given spelling is not there); from the first component
    that cannot be listed on, as given."""
    out = Path(path.anchor)
    parts = path.parts[1:]
    for i, name in enumerate(parts):
        try:
            names = os.listdir(out)
        except OSError:
            return out.joinpath(*parts[i:])
        if name not in names:
            key = unicodedata.normalize("NFC", name).casefold()
            name = next((n for n in names if unicodedata.normalize("NFC", n).casefold() == key), name)
        out = out / name
    return out


def _rule_glob(glob: str) -> str:
    """A repo-relative ``orch.protected`` glob as the pattern part of a deny rule.

    The dialect's ``*``, ``?`` and whole-segment ``**`` mean the same in gitignore; a
    trailing ``/`` is ``/**``; other syntax characters become ``?`` (``_RULE_SYNTAX``), and
    so do trailing spaces, which gitignore drops."""
    if not isinstance(glob, str) or not glob or glob.startswith(("/", "~")):
        raise ValueError(f"write_deny glob is not repo-relative: {glob!r}")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in glob):
        raise ValueError(f"write_deny glob has a control character: {glob!r}")
    if glob.endswith("/"):
        glob += "**"
    segs: list[str] = []
    for seg in glob.split("/"):
        if seg in ("", ".", ".."):
            raise ValueError(f"write_deny glob has an empty, '.' or '..' segment: {glob!r}")
        if seg == "**" and segs and segs[-1] == "**":
            continue
        segs.append("".join("?" if ch in _RULE_SYNTAX else ch for ch in seg))
    pattern = "/".join(segs)
    kept = pattern.rstrip(" ")
    return kept + "?" * (len(pattern) - len(kept))


def _write_deny_problems(launch: Launch, perms: Any) -> list[Problem]:
    """DN-33: every deny rule of ``launch.write_deny`` is in the settings file."""
    deny = perms.get("deny") if isinstance(perms, dict) else None
    have = {r for r in deny if isinstance(r, str)} if isinstance(deny, list) else set()
    try:
        want = write_deny_rules(launch.cwd, launch.write_deny)
    except ValueError as e:
        return [Problem(code=pc.WRITE_DENY_MISSING, detail=str(e)[:300])]
    missing = [r for r in want if r not in have]
    if not missing:
        return []
    detail = f"{len(missing)} of {len(want)} rules missing, first {missing[0]!r}"
    return [Problem(code=pc.WRITE_DENY_MISSING, detail=detail[:300])]


def _settings_problems(text: str, *, needs_sandbox: bool) -> list[Problem]:
    try:
        settings = json.loads(text)
    except ValueError:
        return [Problem(code=pc.SETTINGS_INVALID, detail="not JSON")]
    if not isinstance(settings, dict):
        return [Problem(code=pc.SETTINGS_INVALID, detail="not an object")]
    problems: list[Problem] = []
    if "apiKeyHelper" in settings:
        problems.append(
            Problem(code=pc.SETTINGS_API_KEY_HELPER, detail="apiKeyHelper outranks the setup-token (§6.3)")
        )
    if "env" in settings:
        problems.append(Problem(code=pc.SETTINGS_ENV_BLOCK, detail="settings env can switch provider or key"))
    for key in sorted(FORBIDDEN_SETTINGS_KEYS & set(settings)):
        problems.append(Problem(code=pc.SETTINGS_FORBIDDEN_KEY, detail=key))
    perms = settings.get("permissions")
    perms = perms if isinstance(perms, dict) else {}
    if perms.get("defaultMode") == "bypassPermissions":
        problems.append(Problem(code=pc.SETTINGS_BYPASS_MODE))
    if needs_sandbox:
        sandbox = settings.get("sandbox")
        sandbox = sandbox if isinstance(sandbox, dict) else {}
        if not (
            sandbox.get("enabled") is True
            and sandbox.get("failIfUnavailable") is True
            and sandbox.get("allowUnsandboxedCommands") is False
        ):
            problems.append(
                Problem(
                    code=pc.SANDBOX_NOT_ENFORCED,
                    detail="Bash needs enabled, failIfUnavailable, no unsandboxed retry",
                )
            )
    return problems


def _settings_obj(launch: Launch) -> dict[str, Any] | None:
    """The ``--settings`` file of the launch as an object; None when absent or not an object."""
    path = _flag_value(list(launch.argv), "--settings")
    if path is None:
        return None
    text = {Path(p): t for p, t in launch.files.items()}.get(Path(path))
    if text is None:
        return None
    try:
        settings = json.loads(text)
    except ValueError:
        return None
    return settings if isinstance(settings, dict) else None


def _expected_mode(launch: Launch) -> str | None:
    """``--permission-mode`` when given, else ``permissions.defaultMode`` of the settings file.

    "manual" counts as "default" (``_MODE_ALIASES``)."""
    flag = _flag_value(list(launch.argv), "--permission-mode")
    if flag is not None:
        return _MODE_ALIASES.get(flag, flag)
    settings = _settings_obj(launch)
    perms = settings.get("permissions") if settings is not None else None
    mode = perms.get("defaultMode") if isinstance(perms, dict) else None
    return _MODE_ALIASES.get(mode, mode) if isinstance(mode, str) else None


def _flag_value(argv: Sequence[str], flag: str) -> str | None:
    """Value of ``flag`` (``--flag value`` or ``--flag=value``) before a ``--`` terminator."""
    for i, tok in enumerate(argv):
        if tok == "--":
            return None
        if tok == flag:
            return argv[i + 1] if i + 1 < len(argv) else None
        if tok.startswith(flag + "="):
            return tok[len(flag) + 1 :]
    return None


def _options(argv: Sequence[str]) -> list[str]:
    """argv tokens before a ``--`` terminator (the prompt is not a flag)."""
    out: list[str] = []
    for tok in argv:
        if tok == "--":
            break
        out.append(tok)
    return out


def _split_tools(value: str | None) -> set[str]:
    if not value:
        return set()
    return {t for t in re.split(r"[,\s]+", value) if t}


def _inside(child: Path, parent: Path) -> bool:
    """True when ``child`` is ``parent`` or below it, literally or after resolving links."""
    c, p = Path(os.path.abspath(child)), Path(os.path.abspath(parent))
    if c == p or c.is_relative_to(p):
        return True
    rc, rp = Path(os.path.realpath(c)), Path(os.path.realpath(p))
    return rc == rp or rc.is_relative_to(rp)


def _same_path(a: str, b: Path) -> bool:
    pa, pb = Path(os.path.abspath(a)), Path(os.path.abspath(b))
    return pa == pb or Path(os.path.realpath(pa)) == Path(os.path.realpath(pb))


def _list(value: Any) -> list[Any]:
    return value if isinstance(value, list) else []


def _str(value: Any) -> str | None:
    return value if isinstance(value, str) else None


def _bool(value: Any) -> bool | None:
    return value if isinstance(value, bool) else None


#: ``Init.sandbox`` values that mean Bash would run unsandboxed (§7.1), as in agy.
SANDBOX_OFF_STATES = frozenset({"disabled"})


def _sandbox_state(value: Any) -> str | None:
    """init ``sandbox_enabled`` (an internal field of 2.1.336/2.1.337: true, false or
    "unknown") as ``Init.sandbox``. Anything else is None: it proves nothing."""
    return {True: "enabled", False: "disabled"}.get(value) if isinstance(value, bool) else None


def _int(value: Any) -> int | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    return None


def _float(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, int | float):
        return None
    return float(value)


def _epoch_seconds(value: Any) -> float | None:
    """``resetsAt`` -> epoch seconds. P0-CONFIRM the unit: values above 1e11 are taken
    as milliseconds, ISO 8601 strings are parsed too."""
    if isinstance(value, str):
        try:
            return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()
        except ValueError:
            return None
    number = _float(value)
    if number is None or number <= 0:
        return None
    return number / 1000.0 if number > 1e11 else number


def _fraction(value: Any) -> float | None:
    """``utilization`` -> 0..1. P0-CONFIRM the scale: values above 1 are taken as percent."""
    number = _float(value)
    if number is None or number < 0:
        return None
    return number / 100.0 if number > 1.0 else number
