"""Antigravity CLI (``agy``) worker and commander adapter (DESIGN §1.9, §7.2, §16.8).

Pure, like every adapter: it builds argv/env/files, checks them before start,
and turns stream-json stdout and stderr into ``orch.types`` events. It never
spawns ``agy``.

Formats are modeled on agy 1.5.24 from its changelog and binary strings
(tests/fixtures/agy/SOURCES.md) and on the agy 1.5.25 paid P0 recordings
(tests/fixtures/recorded/agy/). Anything a paid P0 run must still confirm is
marked ``P0-CONFIRM`` and defaults to the safer choice.

Login homes (owner decision 2026-12-07, DESIGN §6.3): agy 1.5.25 keeps its login per
HOME. In the paid P0 run every launch with a fresh HOME printed "Authentication
required. Please visit the URL to log in" and waited 60 s, so agy runs with HOME set to
a persistent orch-owned login home (``LaunchSpec.login_home``, ``Paths.agy_home``),
never the person's HOME and never a fresh one. The workdir, ``--settings`` and
``--log-file`` are per run, but the home is not: agy keeps its conversations, their
summaries, knowledge items and memories there, and its sandbox profile lets a run's
commands write the knowledge, memory and scratch folders. So the runner clears those
before each launch and after each run (``CARRYOVER_REL``, ``Launch.home_scrub``), holds
the home's lock for the run (``Launch.home_lock``, one process per home across orch's
processes), and checks the home's own config files by content (``check_home_file``),
not hashed, because agy rewrites its settings.json at every start (it did so even in
runs that ended at the login prompt). agy's PATH shim ``bin/agentapi``, also rewritten at
every start, is removed with the stores and checked by content after the run: it must
name the agy that ran (``AGENTAPI_REL``).
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import stat
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from types import MappingProxyType
from typing import Any, ClassVar

from orch import problem_codes as pc
from orch.adapters.base import (
    UPGRADE_REQUIRED_RE,
    Capability,
    Credential,
    Launch,
    LaunchSpec,
    Role,
    parse_version,
    version_allowed,
)
from orch.envbuild import base_worker_env, finalize
from orch.mcp.tools import ORCH_TOOLS, SERVER_NAME
from orch.types import (
    Error,
    ErrorKind,
    Event,
    Init,
    McpServer,
    Problem,
    Result,
    Text,
    ToolResult,
    ToolUse,
    Unknown,
    Usage,
)

HARNESS = "agy"
TESTED_VERSIONS = ">=1.5.24,<=1.5.25"
CREDENTIAL_KIND = "agy_os_login"  # the OS user's own Google login, no value (§6.3)
AUTOUPDATE_ENV: Mapping[str, str] = MappingProxyType({"AGY_CLI_DISABLE_AUTO_UPDATE": "true"})  # §4.7

# Files agy reads under HOME (1.5.24 strings, §7.2).
SETTINGS_REL = Path(".gemini/antigravity-cli/settings.json")
MCP_CONFIG_REL = Path(".gemini/config/mcp_config.json")
SHARED_CONFIG_REL = Path(".gemini/config/config.json")  # shared permission rules
HOOKS_REL = Path(".gemini/config/hooks.json")
CLI_HOOKS_REL = Path(".gemini/antigravity-cli/hooks.json")
#: Global rules agy adds to every conversation under that HOME (1.5.25 strings:
#: "~/.gemini/GEMINI.md, ~/.gemini/AGENTS.md, or their ~/.gemini/config/ counterparts").
#: orch writes none. In a login home shared by workers and judges one would carry text from
#: one run (a build worker) into the next (its judge), so each must be absent or blank.
GLOBAL_RULES_REL = (
    Path(".gemini/GEMINI.md"),
    Path(".gemini/AGENTS.md"),
    Path(".gemini/config/GEMINI.md"),
    Path(".gemini/config/AGENTS.md"),
)
#: P1a-DEFAULT (§7.2, §9.3): workspace files agy puts into the model by itself. The
#: fourth paid P0 batch (agy 1.5.25, 2026-12-07, agy-workspace-rules) got the canary word
#: of a workdir AGENTS.md, GEMINI.md and .agents/rules/ back with --settings and
#: --disable-slash-commands on. Names from the 1.5.25 binary strings: the rule files,
#: whose folder walk may go below the workdir top, at any depth; the customization
#: folders (rules, skills, workflows, hooks, MCP, custom agents) ``.agents``/``.agent`` at
#: any depth too (never source code), ``_agents``/``_agent`` only at the top (a source
#: package may be called that). P0-CONFIRM: which depths agy really reads.
WORKSPACE_RULE_NAMES = ("AGENTS.md", "GEMINI.md", ".agents", ".agent")
WORKSPACE_RULE_ROOT_NAMES = ("_agents", "_agent")
#: Global customizations agy 1.5.25 loads from HOME besides the rules files: the
#: ``~/.gemini/config`` tree its binary documents (rules, skills, plugins with their own
#: rules, hooks, MCP servers and sidecars, custom agents, workflows) and its sandbox
#: profile lists as read paths, the user-global skills (changelog: "discovery of
#: user-global skills in ~/.agents/skills") and the CLI's own skills folder. orch writes
#: none of them: each must be absent (a folder, even an empty one, or a symlink is refused
#: by the runner's read, ``orch.proc``) or a blank file. Not here: agy's own
#: ``antigravity-cli/builtin`` (shipped skills and plugins) and ``antigravity-cli/mcp``
#: (per-server tool lists agy caches for the commander's orch server).
CUSTOMIZATION_REL = (
    Path(".gemini/config/rules"),
    Path(".gemini/config/rules.json"),
    Path(".gemini/config/skills"),
    Path(".gemini/config/skills.json"),
    Path(".gemini/config/plugins"),
    Path(".gemini/config/plugins.json"),
    Path(".gemini/config/agents"),
    Path(".gemini/config/agents.json"),
    Path(".gemini/config/workflows"),
    Path(".gemini/config/workflows.json"),
    Path(".gemini/config/global_workflows"),
    Path(".gemini/config/sidecars"),
    Path(".gemini/antigravity-cli/skills"),
    Path(".agents"),
)
#: agy's PATH shim in a login home (1.5.25 strings: "the PATH shim (agentapi /
#: agentapi.bat)"; commands of a run call ``agentapi new-conversation`` and the like
#: through it). agy writes it at every start from ``AGENTAPI_FORMAT`` with the path of the
#: agy that ran: measured 2026-12-08 in the owner's login home, a 0755 file of exactly
#: those two lines, rewritten by each paid run. A run's commands exec what it names, so
#: after each run it must be absent or exactly that wrapper naming the launch's own agy
#: (``check_home_file``, ``agentapi_kind``), and the runner removes it before each launch
#: and after each run (``HOME_SCRUB_REL``): what another agy left there (``orch-p0
#: agy-login`` or a paid check with the PATH agy, an older pinned copy) never blocks a
#: launch and never runs inside one.
AGENTAPI_REL = Path(".gemini/antigravity-cli/bin/agentapi")
#: agy 1.5.25's own format string for the shim (binary strings), ``{exe}`` for its ``%s``.
AGENTAPI_FORMAT = '#!/bin/sh\nexec "{exe}" agentapi "$@"\n'
#: Files of the login home that carry state from one run into the next. Checked by
#: content before each launch and after each run (``check_home_file``), never hashed:
#: agy 1.5.25 rewrote settings.json in every paid P0 run, also in runs that stopped at the
#: login prompt before any model turn (agy-commander-lock: 1 s, no init), so a changed
#: hash says nothing about the worker. What orch writes itself (the ``--settings`` file)
#: is hashed (``Launch.watched_files``).
HOME_FILES_REL = (
    SETTINGS_REL,
    MCP_CONFIG_REL,
    SHARED_CONFIG_REL,
    HOOKS_REL,
    CLI_HOOKS_REL,
    *GLOBAL_RULES_REL,
    *CUSTOMIZATION_REL,
    AGENTAPI_REL,
)
#: What agy 1.5.25 keeps in a login home from one conversation for the next: the
#: conversation store and its summaries ("cascade-conversation-history-config" is on,
#: max_conversations 20; the built-in prompt says past conversation logs can be
#: retrieved), each conversation's brain folder, implicit context, and the knowledge items
#: ("At the start of each conversation, you receive KI summaries") and memories, plus the
#: scratch, worktree, plugin-data and artifact folders the sandbox profile opens to a
#: run's commands for writing. A worker's planted text there would reach the next judge
#: in the same home before it reads anything, so the runner removes them all before each
#: launch and after each run (``Launch.home_scrub``, ``orch.proc.scrub_home``): every run
#: starts from the login, settings and agy's own installed files only. Names from the
#: 1.5.25 sandbox profile and the owner's login home after the paid P0 runs (names only).
#: The summary store ``jetbox_summaries_proto.pb`` (a protobuf file, no -wal/-shm): in the
#: owner's paid agy-home-carryover run of 2026-12-08 it held run 1's whole prompt with the
#: codeword and its workdir URIs, and a later run rewrote it, so it gathers conversations
#: across runs; its siblings by the 1.5.25 strings ("jetbox_summaries.pb", the legacy file
#: agy still reads, and "agyhub_summaries[_proto].pb") go with it. No temporary sibling
#: shows in the strings. P0-CONFIRM: a paid canary that a planted item never reaches a
#: later run (agy-home-carryover, which also fails on a codeword left outside this list).
CARRYOVER_REL = tuple(
    Path(".gemini/antigravity-cli") / name
    for name in (
        "conversations",
        "conversation_summaries.db",
        "conversation_summaries.db-wal",
        "conversation_summaries.db-shm",
        "jetbox_summaries_proto.pb",
        "jetbox_summaries.pb",
        "agyhub_summaries_proto.pb",
        "agyhub_summaries.pb",
        "cache/last_conversations.json",
        "cache/conversation_metadata.json",
        "brain",
        "implicit",
        "knowledge",
        "memory",
        "scratch",
        "worktrees",
        "plugin_data",
        "html_artifacts",
        "browser_recordings",
    )
) + (Path("memory"),)
#: Everything the runner removes from a login home before each launch and after each run
#: (``Launch.home_scrub``): the carryover stores and agy's PATH shim, which agy writes
#: again at start.
HOME_SCRUB_REL = (*CARRYOVER_REL, AGENTAPI_REL)
#: Keys of agy's home and session JSON files whose spelling matters, by their case-folded
#: form. agy is a Go binary: encoding/json matches object keys to its struct tags without
#: regard to case and keeps the first map's entries when a key repeats, where Python's
#: ``json.loads`` is exact and keeps the last. ``_loads`` refuses both differences.
_CASE_SENSITIVE_KEYS = {
    k.casefold(): k
    for k in (
        "mcpServers",
        "permissions",
        "allow",
        "deny",
        "toolPermission",
        "useG1Credits",
        "modelProvider",
        "agentMode",
        "enableTerminalSandbox",
        "hooks",
    )
}

SETTINGS_FILE = "agy-settings.json"  # in state_dir, passed to --settings
LOG_FILE = "agy.log"  # in state_dir, passed to --log-file

MODE_PLAN = "plan"
MODE_ACCEPT_EDITS = "accept-edits"
#: R1 stays on accept-edits until P0 measures auto mode's quota use (§7.2). ``--mode plan``
#: is not allowed: agy 1.5.25 said "warning: --mode plan has no effect while slash command
#: expansion is disabled." (agy-home-mode-user recording) and orch always passes
#: --disable-slash-commands; plan mode is the "/plan" prompt prefix (changelog 1.5.x).
ALLOWED_MODES = frozenset({MODE_ACCEPT_EDITS})
#: Modes that can write; they must run with --sandbox (§7.1).
WRITE_MODES = frozenset({MODE_ACCEPT_EDITS, "auto"})
#: ``agentMode`` "" is agy's Default mode ("request-review": edits and commands wait for
#: an approval print mode never gives). R0 and the commander run in it, set through
#: ``--settings`` because no ``--mode`` value names it; without it a session with no saved
#: mode starts in Auto (changelog 1.5.7). P0-CONFIRM: that --settings applies agentMode.
DEFAULT_AGENT_MODE = ""
#: toolPermission of R0 and the commander, written explicitly so init reports it either
#: way (see INIT_MODES).
REVIEW_TOOL_PERMISSION = "request-review"
#: The ``--mode`` each role runs in (§7.2, §16.8); None: no ``--mode``, ``agentMode`` ""
#: in the session settings. precheck expects it.
ROLE_MODE: Mapping[Role, str | None] = MappingProxyType(
    {Role.R0: None, Role.R1: MODE_ACCEPT_EDITS, Role.COMMANDER: None}
)
#: What init's ``permission_mode`` may say per role (check_init). Recorded (1.5.25,
#: agy-home-mode-user): an R0 run whose --mode plan had no effect reported
#: "request-review", the Default mode's old name (changelog: "request-review (default)
#: mode") and also the toolPermission default. P0-CONFIRM: whether the field is the agent
#: mode or the toolPermission; an R1 init may say "accept-edits" or "proceed-in-sandbox",
#: and both mean the launch is in effect. A read-only role may also say "plan" (stricter,
#: never writes). "auto" or anything else is drift.
INIT_MODES: Mapping[Role, frozenset[str]] = MappingProxyType(
    {
        Role.R0: frozenset({REVIEW_TOOL_PERMISSION, "default", MODE_PLAN}),
        Role.COMMANDER: frozenset({REVIEW_TOOL_PERMISSION, "default", MODE_PLAN}),
        Role.R1: frozenset({MODE_ACCEPT_EDITS, "proceed-in-sandbox"}),
    }
)
#: Worker roles: launched with --sandbox and enableTerminalSandbox (§7.2 worker command line).
SANDBOXED_ROLES = frozenset({Role.R0, Role.R1})
#: Roles that write: accept-edits with toolPermission proceed-in-sandbox (§7.1, §7.2).
WRITE_ROLES = frozenset({Role.R1})
#: Read-only roles: the LOCKDOWN_DENY rules below (§7.1, §16.8).
LOCKDOWN_ROLES = frozenset({Role.R0, Role.COMMANDER})
EFFORTS = frozenset({"low", "medium", "high", "xhigh", "max"})

#: Deny rules for read-only roles (R0, commander): shell, writes, web (§7.1, §16.8).
#: Rule grammar from the binary's embedded docs: command(...), write_file(...), read_url(...).
#: P0-CONFIRM: which tools --mode plan blocks by itself (not in --help); these rules are
#: defense in depth.
LOCKDOWN_DENY = ("command(*)", "write_file(*)", "read_url(*)", "execute_url(*)")

#: The commander's allow rules: one per orch tool (§16.8). Headless Default mode cannot ask,
#: so it auto-denied every orch MCP call without a rule ("user denied permission for
#: mcp(orch/status)", agy 1.5.25 and 1.5.29 paid runs). The embedded docs give the grammar
#: mcp(<server_name>/<tool_name>) with exact names and no server wildcard, and forbid mcp(*).
#: These are the only allow rules besides a worker's own paths; precheck refuses any other.
COMMANDER_MCP_ALLOW = tuple(f"mcp({SERVER_NAME}/{tool})" for tool in ORCH_TOOLS)

#: Never used by the adapter; refused by precheck (§7.2, §16.8).
FORBIDDEN_FLAGS = frozenset(
    {
        "--dangerously-skip-permissions",
        "--continue",
        "-c",
        "--conversation",
        "-r",
        "--resume",
        "--remote-agent",
        "--remote-control",
        "--prompt-interactive",
        "-i",
        "--add-dir",  # would widen the workspace past workdir
        "--agent",  # custom agents bring their own tools
        "--project",
        "--new-project",
    }
)
#: Flags that take a value (agy 1.5.24 --help). Everything else is boolean.
_VALUE_FLAGS = frozenset(
    {
        "-p",
        "--print",
        "--prompt",
        "--output-format",
        "--input-format",
        "--settings",
        "--log-file",
        "--mode",
        "--model",
        "--effort",
        "--json-schema",
        "--print-timeout",
        "--add-dir",
        "--agent",
        "--conversation",
        "-r",
        "--resume",
        "--project",
    }
)
_PROMPT_FLAGS = ("-p", "--print", "--prompt")

#: Env keys that move agy off the subscription route (§1.1, §1.10, §6.3).
API_ROUTE_ENV = frozenset(
    {
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_GEMINI_BASE_URL",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "AGY_ADC_AUTH",
        "GOOGLE_GENAI_USE_VERTEXAI",
        "GOOGLE_GENAI_USE_ENTERPRISE",
        "GOOGLE_VERTEX_BASE_URL",
        "GOOGLE_CLOUD_PROJECT",
    }
)
_VENDOR_ENV_PREFIXES = ("GEMINI_", "GOOGLE_", "AGY_", "ANTIGRAVITY_", "CLOUDSDK_")

CAPABILITY = Capability(
    harness=HARNESS,
    auth_check_point="prestart_only",  # init has no auth info (§6.3)
    auth_concurrency="per_home",  # P0-CONFIRM: shared vs per_home (§6.3, #2098)
    credential_delivery="os_user_login",
    serving_model_visible=False,  # §1.7
    limit_signals=("agy usage", "AGY_ERROR", "exit 3"),  # §1.6
    commander_tool_lock="settings_permissions_deny+dedicated_login_home",  # §16.8, P0 lock test
    halts_without_sandbox=False,  # runs unsandboxed where user namespaces are blocked (§7.1)
    cache_ttl_s=300,  # assumed 5 min until measured (§16.8)
    catalog_cmd=("models",),  # 1.5.25: one "<id>\t<display name>" line per model (parse_models)
    tested_versions=TESTED_VERSIONS,
    required_flags=(
        "-p",
        "--output-format",
        "--input-format",
        "--disable-slash-commands",
        "--settings",
        "--log-file",
        "--mode",
        "--model",
        "--effort",
        "--sandbox",
        "--json-schema",
    ),
    autoupdate_env=AUTOUPDATE_ENV,
    workspace_rule_names=WORKSPACE_RULE_NAMES,
    workspace_rule_root_names=WORKSPACE_RULE_ROOT_NAMES,
    text_chunks=True,  # 1.5.25: one Text per non-empty text_delta chunk (_step)
)


@dataclass(frozen=True, kw_only=True)
class QuotaBucket:
    """One window of one quota group from ``agy usage`` (§1.6, §17.6)."""

    group: str
    window: str  # "five_hour" | "weekly" | the window as reported
    #: ``remaining_fraction``, 0.0 to 1.0. None: missing or not a fraction (fail closed).
    remaining: float | None
    #: ``reset_time`` as epoch seconds. None: missing, unreadable, or the epoch itself,
    #: which agy 1.5.25 writes for a window nothing has used yet.
    resets_at: float | None
    raw: Any = field(default=None, repr=False, compare=False)


@dataclass(frozen=True, kw_only=True)
class QuotaGroup:
    """One quota group from ``agy usage``: models that share a weekly and a 5-hour window."""

    name: str
    #: Display names read from the group description ("Gemini 4 Neon", "Orchestrator (Neon)").
    models: tuple[str, ...]
    buckets: tuple[QuotaBucket, ...]


@dataclass(frozen=True, kw_only=True)
class Headroom:
    """What one ``agy usage`` answer says about one model's quota (§4.4 rule 9, §17.6).

    ``left``: True when every window of the model's group has some left, False when one
    is spent, None when the model maps to no single group or a window cannot be read.
    """

    left: bool | None
    group: str | None = None
    #: The window that binds: the spent one (latest reset), else the one with least left.
    window: str | None = None
    remaining: float | None = None
    resets_at: float | None = None


class AgyAdapter:
    """``agy`` worker (R0, R1) and commander adapter.

    HOME is a login home (owner decision 2026-12-07, §6.3): ``LaunchSpec.login_home``,
    else ``login_home`` here; a launch without one is refused (agy would wait 60 s on a
    login prompt). Workers write nothing into it: their settings go through
    ``--settings`` only, and they get no MCP servers (the home is shared by every worker
    that uses it, one at a time). The commander gets its own login home (§16.8, §17.6),
    where orch writes its mcp_config.json (orch only). ``LaunchSpec.home`` is not used.

    ``allow_google_ai_credits`` mirrors policy.toml ``[credits]`` (§19.2) and is the
    second gate: a launch writes ``useG1Credits: true`` only when its
    ``LaunchSpec.allow_google_ai_credits`` is true, and precheck refuses that launch
    unless this adapter flag is true as well.

    ``protected_dirs``: control and state dirs the file tools must not read (§19.1).
    Default: ``~/.config/agent-orchestrator`` and ``~/.local/state/agent-orchestrator``
    under the manager's own home. Each launch's ``state_dir`` is added to them.

    ``secret_paths``: the person's credential files and dirs (absolute,
    ``base.home_secret_paths(skip=(".gemini",))``: agy's own login stays usable),
    denied to the file tools like the protected dirs.
    P0-CONFIRM: whether agy's terminal sandbox can deny reads; these rules cover
    its file tools only.
    """

    harness: ClassVar[str] = HARNESS
    capability: ClassVar[Capability] = CAPABILITY

    def __init__(
        self,
        *,
        login_home: Path | None = None,
        allow_google_ai_credits: bool = False,
        protected_dirs: Sequence[Path] | None = None,
        secret_paths: Sequence[Path] = (),
    ) -> None:
        self.login_home = _abs(login_home) if login_home is not None else None
        self.allow_google_ai_credits = allow_google_ai_credits
        if protected_dirs is None:
            home = Path.home()
            protected_dirs = (
                home / ".config" / "agent-orchestrator",
                home / ".local" / "state" / "agent-orchestrator",
            )
        self.protected_dirs = tuple(_abs(p) for p in protected_dirs)
        self.secret_paths = tuple(_abs(p) for p in secret_paths)

    # ------------------------------------------------------------------ launch

    def build_launch(self, spec: LaunchSpec) -> Launch:
        _check_credential(spec.credential)
        if "allow_google_ai_credits" in spec.extra_settings:
            raise ValueError("use LaunchSpec.allow_google_ai_credits, not an extra_settings key (§19.2)")
        if spec.tools is not None:
            raise ValueError("agy has no tool-list flag; tools are limited by mode and permissions")
        if (spec.prompt is None) == (not spec.stream_input):
            raise ValueError("give exactly one of prompt or stream_input")
        if not spec.model:
            raise ValueError("model must be explicit (§7.2)")
        if spec.effort is not None and spec.effort not in EFFORTS:
            raise ValueError(f"unknown effort {spec.effort!r}")
        role = spec.role
        if role is Role.COMMANDER:
            if not spec.stream_input:
                raise ValueError("the commander reads stream-json from stdin (§16.8)")
            if set(spec.mcp_servers) != {"orch"}:
                raise ValueError("the commander's mcp_config.json must list only 'orch' (§16.8)")
            if spec.json_schema:
                raise ValueError("--json-schema is not used for the commander")

        mode = ROLE_MODE[role]
        raw_home = spec.login_home if spec.login_home is not None else self.login_home
        if raw_home is None:
            raise ValueError(LOGIN_HOME_MISSING)
        home = _abs(raw_home)
        if role is not Role.COMMANDER and spec.mcp_servers:
            raise ValueError("agy workers get no MCP servers: their login home is shared by every worker")

        settings_text = _dump(self._settings(spec, home))
        settings_path = spec.state_dir / SETTINGS_FILE
        log_path = spec.state_dir / LOG_FILE

        argv = [spec.exe]
        if spec.stream_input:
            # P0-CONFIRM: a valueless -p is an error since 1.1.18, so stream input
            # relies on --input-format alone to select print mode.
            argv += ["--input-format", "stream-json"]
        else:
            argv += ["-p", str(spec.prompt)]
        argv += [
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--settings",
            str(settings_path),
            "--log-file",
            str(log_path),
        ]
        if mode is not None:
            argv += ["--mode", mode]
        argv += ["--model", spec.model]
        if spec.effort:
            argv += ["--effort", spec.effort]
        if role is not Role.COMMANDER:
            # §7.2 worker command line. P0-CONFIRM: that the sandbox really turns on.
            argv.append("--sandbox")
            if spec.json_schema:
                argv += ["--json-schema", spec.json_schema]

        files: dict[Path, str] = {settings_path: settings_text}
        if role is Role.COMMANDER:
            # The commander's own login home (§16.8): orch's server only, rewritten each
            # launch. Workers' homes get nothing: check_home_file refuses servers there.
            files[home / MCP_CONFIG_REL] = _dump(
                {"mcpServers": {k: dict(v) for k, v in spec.mcp_servers.items()}}
            )
        # P0-CONFIRM: whether --settings merges with or replaces the home's settings.json
        # (agy-settings-merge). Either way check_home_file keeps that file free of keys
        # that would weaken the session (modelProvider, credits, always-proceed, allow).

        env = base_worker_env(
            source_env=spec.source_env,
            home=home,
            tmpdir=spec.tmpdir,
            git_config_global=spec.git_config_global,
        )
        env.update(AUTOUPDATE_ENV)
        return Launch(
            argv=tuple(argv),
            env=finalize(env),
            cwd=spec.workdir,
            files=files,
            stdin="pipe" if spec.stream_input else "devnull",
            expected_tools=None,  # P0-CONFIRM: agy tool names; commander uses a builtin check instead
            expected_mcp=frozenset(spec.mcp_servers),
            expected_auth_sources=None,  # agy init has no auth info (§6.3)
            watched_files=(settings_path,),
            home_files=tuple(home / rel for rel in HOME_FILES_REL),
            home_scrub=tuple(home / rel for rel in HOME_SCRUB_REL),
            home_lock=home,
            link_guard=tuple(self._protected_for(spec.state_dir, home)),
            role=role,
            allowed_cli_versions=frozenset(spec.allowed_cli_versions),
        )

    def _settings(self, spec: LaunchSpec, home: Path) -> dict[str, Any]:
        """Settings for this session (§7.2). Safety keys win over extra_settings."""
        s: dict[str, Any] = dict(spec.extra_settings)
        s.pop("agentMode", None)  # --mode decides (R1), or Default below (R0, commander)
        # Explicit false by default (§12, §19.2); precheck checks the adapter's own gate.
        s["useG1Credits"] = spec.allow_google_ai_credits is True
        writes = spec.role in WRITE_ROLES
        protected = self._protected_for(spec.state_dir, home)
        deny = _protected_rules(protected, writes=writes)
        # §19.1 exception: the attempt's own paths inside a denied dir (on the Mac,
        # worktrees/<attempt_id>/ under the state dir) are re-opened, and only those.
        # P0-CONFIRM: agy's allow/deny precedence and path glob form. If deny wins, the
        # worker cannot read its own workdir there and fails loudly instead of leaking.
        allow = [
            r
            for p in (_abs(spec.workdir), _abs(spec.tmpdir))
            if any(_is_within(p, d) for d in protected)
            for r in _path_rules(p, writes=writes)
        ]
        if spec.role is Role.R1:
            s["enableTerminalSandbox"] = True
            s["toolPermission"] = "proceed-in-sandbox"
            s["permissions"] = {"allow": allow, "deny": deny}
        else:
            if spec.role is Role.R0:
                s["enableTerminalSandbox"] = True
            if spec.role is Role.COMMANDER:
                allow = [*allow, *COMMANDER_MCP_ALLOW]
            s["agentMode"] = DEFAULT_AGENT_MODE
            s["toolPermission"] = REVIEW_TOOL_PERMISSION
            s["permissions"] = {"allow": allow, "deny": [*LOCKDOWN_DENY, *deny]}
        return s

    def _protected_for(
        self, state_dir: str | os.PathLike[str], home: str | os.PathLike[str] | None = None
    ) -> list[Path]:
        """Dirs the file tools may not read: control and state dirs, the launch's state
        dir, the login home (it holds agy's login, §6.3) and the person's secrets."""
        out: list[Path] = []
        extra = (_abs(home),) if home else ()
        for d in (*self.protected_dirs, _abs(state_dir), *extra, *self.secret_paths):
            if d not in out:
                out.append(d)
        return out

    # ---------------------------------------------------------------- precheck

    def precheck(self, launch: Launch) -> list[Problem]:
        """Refuse a launch whose argv, files or env break the role's locks (§7.1, §7.2, §16.8).

        Mode, sandbox and settings expectations come from ``launch.role``; only a
        hand-built Launch without a role falls back to inferring it (``_launch_role``).
        """
        problems: list[Problem] = []
        pairs, positional = _scan_argv(launch.argv[1:])
        flags = dict(pairs)

        for name, _ in pairs:
            if name in FORBIDDEN_FLAGS:
                problems.append(Problem(code=pc.FORBIDDEN_FLAG, detail=name))
        if positional:
            problems.append(Problem(code=pc.UNEXPECTED_ARGUMENT, detail=" ".join(positional)[:200]))

        prompt_flag = next((f for f in _PROMPT_FLAGS if f in flags), None)
        if prompt_flag is not None:
            value = flags[prompt_flag]
            if not value or value.startswith("-"):
                problems.append(Problem(code=pc.PROMPT_STARTS_WITH_DASH, detail="agy reads it as a flag"))
        elif flags.get("--input-format") != "stream-json":
            problems.append(Problem(code=pc.NO_INPUT, detail="neither -p nor --input-format stream-json"))
        if flags.get("--input-format") == "stream-json" and launch.stdin != "pipe":
            problems.append(Problem(code=pc.STDIN_NOT_PIPE))

        if flags.get("--output-format") != "stream-json":
            problems.append(Problem(code=pc.OUTPUT_FORMAT, detail=str(flags.get("--output-format"))))
        for required in ("--disable-slash-commands", "--settings", "--log-file"):
            if required not in flags:
                problems.append(Problem(code=pc.FLAG_MISSING, detail=required))
        mode = flags.get("--mode")
        role = _launch_role(launch, mode)
        want = ROLE_MODE[role] if role is not None else None
        if mode and mode not in ALLOWED_MODES:
            why = "has no effect with --disable-slash-commands (1.5.25)" if mode == MODE_PLAN else ""
            problems.append(Problem(code=pc.MODE_NOT_ALLOWED, detail=f"{mode} {why}".strip()))
        elif mode and role is not None and mode != want:
            problems.append(
                Problem(
                    code=pc.ROLE_MODE_MISMATCH,
                    detail=f"{role.value} needs {_mode_words(want)}, launch sets --mode {mode}",
                )
            )
        elif not mode and want is not None:
            problems.append(Problem(code=pc.MISSING_MODE, detail="1.5.7+ defaults -p to auto (§7.2)"))
        if not flags.get("--model"):
            problems.append(Problem(code=pc.MISSING_MODEL))
        if (role in SANDBOXED_ROLES or mode in WRITE_MODES) and "--sandbox" not in flags:
            who = role.value if role is not None else f"--mode {mode}"
            problems.append(Problem(code=pc.SANDBOX_MISSING, detail=f"{who} without --sandbox"))

        settings_arg = flags.get("--settings")
        if settings_arg:
            text = launch.files.get(Path(settings_arg))
            if text is None:
                problems.append(Problem(code=pc.SETTINGS_NOT_WRITTEN, detail=settings_arg))
            else:
                problems += self._check_settings(text, role=role, written=True, launch=launch)
        for path, content in launch.files.items():
            if path.name == "settings.json" and Path(settings_arg or "") != path:
                problems += self._check_settings(content, role=role, written=True, launch=launch)
            elif path.name == "mcp_config.json":
                problems += _check_mcp_config(content, launch.expected_mcp)

        problems += _check_workspace_rules(launch.cwd)
        workdir = _real(launch.cwd)
        inside = [str(p) for p in launch.files if _is_within(_real(p), workdir)]
        inside += [
            v for k in ("--settings", "--log-file") if (v := flags.get(k)) and _is_within(_real(v), workdir)
        ]
        for p in inside:
            problems.append(Problem(code=pc.FILE_INSIDE_WORKDIR, detail=p))

        problems += _check_env(launch.env)
        return problems

    def check_disk_settings(self, text: str) -> list[Problem]:
        """Check the login home's settings.json, which agy reads and rewrites itself (§1.1).

        Refused: ``modelProvider`` (API route), ``useG1Credits: true`` without the policy,
        ``toolPermission: always-proceed`` and allow rules (they would add to the session's
        if --settings merges, P0-CONFIRM). The caller reads the file; this stays pure.
        """
        problems = self._check_settings(text, role=None, written=False)
        if any(p.code == pc.SETTINGS_INVALID for p in problems):
            return problems
        obj = _loads(text.lstrip("\ufeff"))
        if obj.get("toolPermission") == "always-proceed":
            problems.append(Problem(code=pc.TOOL_PERMISSION_ALWAYS_PROCEED, detail="home settings.json"))
        allow = _allow_rules(obj)
        if allow:
            problems.append(Problem(code=pc.PERMISSIONS_ALLOW_NOT_EMPTY, detail=str(allow)[:200]))
        return problems

    def check_home_file(self, launch: Launch, path: Path, text: str | None) -> list[Problem]:
        """One file of the login home (``Launch.home_files``), read by the runner before
        the launch and after the run (``orch.proc``); ``text`` None: the file is absent.

        settings.json: ``check_disk_settings``. mcp_config.json: exactly the launch's
        servers (none for a worker; the commander's own file is written by orch).
        config.json (shared permission rules): no allow rules. hooks.json: no hooks.
        GEMINI.md / AGENTS.md (``GLOBAL_RULES_REL``) and the global customizations
        (``CUSTOMIZATION_REL``): blank only. bin/agentapi (``AGENTAPI_REL``): agy's
        two-line wrapper naming the launch's own agy (``agentapi_kind``; the only case
        that reads a file itself: the two binaries, when it names the PATH agy). JSON is
        read as agy's Go decoder would see it:
        a repeated key or a key that differs from agy's only in case is refused (``_loads``).
        P0-CONFIRM: the config.json and hooks.json shapes (1.5.24 strings only); a file
        that does not parse as a JSON object is refused. Each problem is
        ``HOME_FILE_UNSAFE`` naming the file, so it counts as harness drift after a run.
        """
        if text is None:
            return []
        rel = _home_rel(launch, path)
        if rel == AGENTAPI_REL:
            inner = _check_agentapi(launch, text)
        elif path.suffix.lower() == ".md":
            # Global rules: never the file's text in the detail (it is not ours).
            inner = (
                [Problem(code=pc.HOME_FILE_UNSAFE, detail="global rules file is not empty")]
                if text.strip()
                else []
            )
        elif rel in CUSTOMIZATION_REL:
            inner = (
                [Problem(code=pc.HOME_FILE_UNSAFE, detail="global customization file is not empty")]
                if text.lstrip("\ufeff").strip()
                else []
            )
        elif path.name == SETTINGS_REL.name and rel == SETTINGS_REL:
            inner = self.check_disk_settings(text)
        elif path.name == MCP_CONFIG_REL.name:
            inner = _check_mcp_config(text, launch.expected_mcp)
        else:
            inner = _check_rules_file(text, hooks=path.name == HOOKS_REL.name)
        out = []
        for p in inner:
            what = (
                p.detail
                if p.code == pc.HOME_FILE_UNSAFE
                else f"{p.code}{': ' + p.detail if p.detail else ''}"
            )
            out.append(Problem(code=pc.HOME_FILE_UNSAFE, detail=f"{rel}: {what}"[:300]))
        return out

    def login_prompt(self, stderr_text: str) -> bool:
        """agy asked for a login (``LOGIN_PROMPT_RE``): the runner stops the run at once
        instead of letting agy wait 60 s for an OAuth code (``orch.proc``)."""
        return bool(LOGIN_PROMPT_RE.search(stderr_text))

    def _check_settings(
        self, text: str, *, role: Role | None, written: bool, launch: Launch | None = None
    ) -> list[Problem]:
        try:
            obj = _loads(text.lstrip("\ufeff"))
        except ValueError as exc:
            return [Problem(code=pc.SETTINGS_INVALID, detail=str(exc)[:200])]
        if not isinstance(obj, dict):
            return [Problem(code=pc.SETTINGS_INVALID, detail="not a JSON object")]
        problems: list[Problem] = []
        if "modelProvider" in obj:
            # Subscription route means the key is absent; "gemini" bills GEMINI_API_KEY (§1.1).
            problems.append(Problem(code=pc.MODEL_PROVIDER_SET, detail=repr(obj["modelProvider"])))
        credits = obj.get("useG1Credits")
        if credits is True and not self.allow_google_ai_credits:
            problems.append(
                Problem(code=pc.G1_CREDITS_ENABLED, detail="policy allow_google_ai_credits is off")
            )
        elif written and credits is not True and credits is not False:
            problems.append(Problem(code=pc.G1_CREDITS_NOT_EXPLICIT))
        if not written:
            return problems
        if obj.get("toolPermission") == "always-proceed":
            problems.append(Problem(code=pc.TOOL_PERMISSION_ALWAYS_PROCEED))
        perms = obj.get("permissions")
        perms = perms if isinstance(perms, dict) else {}
        deny = perms.get("deny") if isinstance(perms.get("deny"), list) else []
        allow = perms.get("allow")
        reopen: set[str] = set()
        if launch is not None:
            # Only rules that re-open the attempt's own workdir and TMPDIR (§19.1).
            own = [_abs(launch.cwd)] + [_abs(t) for t in [launch.env.get("TMPDIR")] if t]
            for p in own:
                reopen.update(_path_rules(p, writes=role in WRITE_ROLES))
        if role is Role.COMMANDER:
            reopen.update(COMMANDER_MCP_ALLOW)
        if allow and (not isinstance(allow, list) or not set(allow) <= reopen):
            problems.append(Problem(code=pc.PERMISSIONS_ALLOW_NOT_EMPTY, detail=str(allow)[:200]))
        if role in SANDBOXED_ROLES and obj.get("enableTerminalSandbox") is not True:
            problems.append(Problem(code=pc.TERMINAL_SANDBOX_OFF))
        if role in WRITE_ROLES and obj.get("toolPermission") != "proceed-in-sandbox":
            problems.append(Problem(code=pc.TOOL_PERMISSION, detail=str(obj.get("toolPermission"))))
        if role in LOCKDOWN_ROLES:
            if obj.get("agentMode") != DEFAULT_AGENT_MODE:
                detail = f'{role.value} needs agentMode "" (Default), settings have {obj.get("agentMode")!r}'
                problems.append(Problem(code=pc.MISSING_MODE, detail=detail))
            if obj.get("toolPermission") != REVIEW_TOOL_PERMISSION:
                problems.append(Problem(code=pc.TOOL_PERMISSION, detail=str(obj.get("toolPermission"))))
        missing: list[str] = []
        if role in LOCKDOWN_ROLES:
            missing += [r for r in LOCKDOWN_DENY if r not in deny]
        settings_arg = _flag_value(launch.argv, "--settings") if launch is not None else None
        if settings_arg:
            # §19.1: every role's file tools are denied the control and state dirs and
            # the login home. write_file(*) already covers the write rules for read-only roles.
            writes = role in WRITE_ROLES and "write_file(*)" not in deny
            home = launch.env.get("HOME") if launch is not None else None
            required = _protected_rules(self._protected_for(Path(settings_arg).parent, home), writes=writes)
            missing += [r for r in required if r not in deny]
        if missing:
            problems.append(Problem(code=pc.LOCKDOWN_DENY_MISSING, detail=", ".join(missing)[:200]))
        return problems

    # ------------------------------------------------------------------ output

    def parse_stdout_line(self, line: str) -> list[Event]:
        try:
            return _parse_stdout(line)
        except Exception:  # never raise on vendor output
            return [Unknown(harness=HARNESS, raw=line)]

    def parse_stderr(self, text: str) -> list[Event]:
        try:
            return _parse_stderr(text)
        except Exception:
            return [Unknown(harness=HARNESS, raw=text)]

    def check_init(self, init: Init, launch: Launch) -> list[Problem]:
        """Compare the init event with the launch. Each Problem means harness_drift (§7.2).

        The expected mode, the commander lock and the sandbox need come from
        ``launch.role``; a hand-built Launch without a role falls back to argv.
        """
        problems: list[Problem] = []
        flags = dict(_scan_argv(launch.argv[1:])[0])
        role = _launch_role(launch, flags.get("--mode"))
        if role is not None:
            want_modes = INIT_MODES[role]
        else:
            want_modes = frozenset({flags["--mode"]}) if flags.get("--mode") else frozenset()
        got_mode = _norm_mode(init.permission_mode)
        # agy silently falls back to the default mode when the sandbox is missing (§7.1),
        # and a session without a saved mode starts in Auto (1.5.7): both are drift.
        if got_mode is None:
            problems.append(Problem(code=pc.INIT_PERMISSION_MODE_MISSING))
        elif want_modes and got_mode not in want_modes:
            want = "|".join(sorted(want_modes))
            problems.append(Problem(code=pc.PERMISSION_MODE_MISMATCH, detail=f"{got_mode} != {want}"))
        want_model = flags.get("--model")
        # P0-CONFIRM: init.model may be a display name; compared loosely.
        if init.model and want_model and _norm_name(init.model) != _norm_name(want_model):
            problems.append(Problem(code=pc.MODEL_MISMATCH, detail=f"{init.model} != {want_model}"))
        extra_mcp = sorted({s.name for s in init.mcp_servers} - launch.expected_mcp)
        if extra_mcp:
            problems.append(Problem(code=pc.MCP_NOT_ALLOWED, detail=", ".join(extra_mcp)))
        if launch.expected_tools is not None and init.tools and set(init.tools) != launch.expected_tools:
            problems.append(Problem(code=pc.TOOLS_MISMATCH, detail=", ".join(sorted(init.tools))[:300]))
        # The commander's built-in tools are not judged from init: agy 1.5.25 lists its
        # whole tool catalog there whatever the deny rules say (recorded: the R0 run of
        # agy-home-mode-user, with command(*) and write_file(*) denied, listed run_command
        # and write_to_file among 59 tools). The lock is the deny rules (precheck) and the
        # §14 lock test (agy-commander-lock), which looks at the tools actually called.
        if role in WRITE_ROLES and init.sandbox in SANDBOX_OFF_STATES:
            problems.append(Problem(code=pc.SANDBOX_UNAVAILABLE, detail=f"init sandbox={init.sandbox}"))
        if init.cwd and _real(_strip_file_uri(init.cwd)) != _real(launch.cwd):
            problems.append(Problem(code=pc.CWD_MISMATCH, detail=init.cwd))
        # §4.7: the binary pinned at detection can be updated in place (the person's own agy
        # runs auto-update), so the version the session reports is checked every launch.
        # P0-CONFIRM: that init always carries "version" and that it is the CLI's X.Y.Z (the
        # field name is a guess, tests/fixtures/agy/SOURCES.md). Until then a missing value or
        # one without X.Y.Z (a protocol number) is not refused, only an X.Y.Z out of range.
        # A version orch followed after its free checks (``orch.cliver``, owner decision 3)
        # arrives in ``launch.allowed_cli_versions`` and passes too.
        reported = parse_version(init.cli_version)
        if reported is not None and not version_allowed(
            reported, CAPABILITY.tested_versions, launch.allowed_cli_versions
        ):
            problems.append(Problem(code=pc.CLI_VERSION_UNTESTED, detail=(init.cli_version or "")[:80]))
        return problems

    def encode_user_message(self, text: str) -> str:
        """One ``--input-format stream-json`` line WITHOUT the trailing newline.

        ``proc.Running.send_line`` adds the newline (WorkerAdapter contract).

        Shape from 1.5.24 strings: an "event" field and a "user" message whose
        content is a string or text blocks. P0-CONFIRM against a real session.
        """
        return json.dumps({"event": "user", "message": {"content": text}})

    # ------------------------------------------------------------------ usage

    @staticmethod
    def usage_argv(exe: str) -> tuple[str, ...]:
        """``agy usage --output-format json``: quota without spending it (§1.6, 1.5.22+)."""
        return (exe, "usage", "--output-format", "json")

    @staticmethod
    def models_argv(exe: str) -> tuple[str, ...]:
        """``agy models``: model ids and display names, no model turn (``parse_models``)."""
        return (exe, *(CAPABILITY.catalog_cmd or ("models",)))


# ---------------------------------------------------------------- helpers


def _check_credential(cred: Credential) -> None:
    if cred.kind != CREDENTIAL_KIND:
        # gemini_api (GEMINI_API_KEY + modelProvider) is a P3 offering (§6.3).
        raise ValueError(f"agy accepts only credential kind {CREDENTIAL_KIND!r}, not {cred.kind!r}")
    if cred.value is not None:
        raise ValueError("agy_os_login carries no value; the OS user's login is used")


def _dump(obj: Any) -> str:
    return json.dumps(obj, indent=2, sort_keys=True) + "\n"


def _norm_flag(token: str) -> str:
    # Go flag parsing treats -name and --name alike.
    bare = token.lstrip("-")
    return f"-{bare}" if len(bare) == 1 else f"--{bare}"


def _scan_argv(args: Iterable[str]) -> tuple[list[tuple[str, str | None]], list[str]]:
    """Split argv (without argv[0]) into (flag, value) pairs and positionals."""
    items = list(args)
    pairs: list[tuple[str, str | None]] = []
    positional: list[str] = []
    i = 0
    while i < len(items):
        tok = items[i]
        if tok.startswith("-") and tok.strip("-"):
            name, eq, value = tok.partition("=")
            name = _norm_flag(name)
            if eq:
                pairs.append((name, value))
            elif name in _VALUE_FLAGS:
                pairs.append((name, items[i + 1] if i + 1 < len(items) else None))
                i += 1
            else:
                pairs.append((name, None))
        else:
            positional.append(tok)
        i += 1
    return pairs, positional


def _abs(p: str | os.PathLike[str]) -> Path:
    return Path(os.path.abspath(os.fspath(p)))


def _path_rules(p: Path, *, writes: bool) -> list[str]:
    """read_file (and write_file) rules for ``p`` and everything below it.

    Grammar from the binary's embedded docs, e.g. ``read_file(/Users/alice/notes)``.
    P0-CONFIRM: whether a bare path already covers its subtree; both forms are listed.
    """
    tools = ("read_file", "write_file") if writes else ("read_file",)
    return [f"{t}({p}{suffix})" for t in tools for suffix in ("", "/**")]


def _protected_rules(protected: Iterable[Path], *, writes: bool) -> list[str]:
    return [r for d in protected for r in _path_rules(d, writes=writes)]


def _flag_value(argv: Iterable[str], flag: str) -> str | None:
    pairs, _ = _scan_argv(list(argv)[1:])
    return dict(pairs).get(flag)


def _real(p: str | os.PathLike[str]) -> Path:
    return Path(os.path.realpath(os.fspath(p)))


def _is_within(path: Path, root: Path) -> bool:
    return path == root or path.is_relative_to(root)


def _strip_file_uri(value: str) -> str:
    return value[len("file://") :] if value.startswith("file://") else value


def _check_workspace_rules(cwd: Path | str) -> list[Problem]:
    """A workspace rule file or folder at the top of the workdir (``WORKSPACE_RULE_NAMES``,
    any case, a symlink too): agy would put it into the model (§7.2, §9.3). orch's own
    workdirs and judge snapshots never hold one (``base.workspace_rule_hider``); this is
    the last check before spawn. Deeper ones are left to that hiding: no tree walk here."""
    names = {n.casefold() for n in (*WORKSPACE_RULE_NAMES, *WORKSPACE_RULE_ROOT_NAMES)}
    try:
        found = sorted(n for n in os.listdir(cwd) if n.casefold() in names)
    except OSError:
        return []  # a missing workdir is proc's and the init check's to report
    return [Problem(code=pc.WORKSPACE_RULES_PRESENT, detail=n) for n in found]


def _check_env(env: Mapping[str, str]) -> list[Problem]:
    problems: list[Problem] = []
    for key in sorted(env):
        if key in AUTOUPDATE_ENV:
            continue
        if key in API_ROUTE_ENV:
            problems.append(Problem(code=pc.ENV_FORBIDDEN_KEY, detail=key))
        elif key.startswith(_VENDOR_ENV_PREFIXES):
            problems.append(Problem(code=pc.VENDOR_ENV, detail=key))
    for key, value in AUTOUPDATE_ENV.items():
        if env.get(key) != value:
            problems.append(Problem(code=pc.AUTOUPDATER_ENABLED, detail=key))
    if not env.get("HOME"):
        problems.append(Problem(code=pc.HOME_MISSING))
    return problems


def _strict_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    seen: set[str] = set()
    for key, _ in pairs:
        folded = key.casefold()
        if folded in seen:
            raise ValueError(f"key {key!r} appears twice (agy keeps the first, Python the last)")
        seen.add(folded)
        canonical = _CASE_SENSITIVE_KEYS.get(folded)
        if canonical is not None and key != canonical:
            raise ValueError(f"key {key!r} differs from {canonical!r} only in case (agy reads it as that)")
    return dict(pairs)


def _loads(text: str) -> Any:
    """``json.loads`` for agy's JSON files: a ValueError for a repeated key (any case) or
    a key that case-folds to one of ``_CASE_SENSITIVE_KEYS`` but is spelled otherwise."""
    return json.loads(text, object_pairs_hook=_strict_object)


def _check_mcp_config(text: str, expected: frozenset[str]) -> list[Problem]:
    # agy 1.5.25 creates an empty mcp_config.json in a login home by itself (seen in the
    # owner's login home on 2026-12-07): an empty or blank file has no servers.
    if not text.lstrip("\ufeff").strip():
        text = "{}"
    try:
        obj = _loads(text.lstrip("\ufeff"))
        servers = obj.get("mcpServers", {})
        names = set(servers) if isinstance(servers, dict) else None
    except (ValueError, AttributeError):
        names = None
    if names is None:
        return [Problem(code=pc.MCP_CONFIG_INVALID)]
    if names != expected:
        return [Problem(code=pc.MCP_CONFIG_MISMATCH, detail=", ".join(sorted(names ^ expected)))]
    return []


#: Message of the ValueError for a launch without a login home (owner decision 2026-12-07).
LOGIN_HOME_MISSING = "agy needs a login home (LaunchSpec.login_home): a fresh HOME is never logged in"


def _mode_words(mode: str | None) -> str:
    return f"--mode {mode}" if mode else 'no --mode (agentMode "" in --settings)'


def _allow_rules(obj: Mapping[str, Any]) -> list[Any]:
    perms = obj.get("permissions")
    allow = perms.get("allow") if isinstance(perms, dict) else None
    return list(allow) if isinstance(allow, list) else ([allow] if allow else [])


def _home_rel(launch: Launch, path: Path) -> Path:
    home = launch.env.get("HOME")
    try:
        return path.relative_to(home) if home else path
    except ValueError:
        return path


_AGENTAPI_RE = re.compile(r'#!/bin/sh\nexec "(/[^"\\$`\x00-\x1f\x7f]*)" agentapi "\$@"\n')


#: ``agentapi_kind``: what bin/agentapi names, without the path itself. The first three
#: are agy's own wrapper for this launch; the others are refused (``_check_agentapi``).
AGENTAPI_OK_KINDS = frozenset({"launch_exe", "launch_exe_realpath", "path_agy_same_bytes"})
_AGENTAPI_PROBLEMS = {
    "not_wrapper": "not agy's two-line agentapi wrapper",
    "no_launch_exe": "agentapi wrapper, but no absolute exe to compare",
    "other_file": "agentapi wrapper names another file than the launched agy",
}


def agentapi_kind(launch: Launch, text: str | None) -> str:
    """What bin/agentapi of the login home (``AGENTAPI_REL``) names, as a word that holds
    no path: "absent"; "launch_exe" or "launch_exe_realpath" (``argv[0]`` as given or its
    real path: the expected case); "path_agy_same_bytes" (``agy`` on the launch's PATH, as
    the lookup gives it or its real path, whose bytes equal the launched file's);
    "other_file"; "not_wrapper" (not exactly ``AGENTAPI_FORMAT`` with an absolute path the
    shell takes as written: no quote, backslash, ``$``, backtick or control character);
    "no_launch_exe".

    P0-CONFIRM: that agy names the launched copy (Go's os.Executable). The paid runs of
    2026-12-08 launched the PATH agy itself, so they cannot tell; a rerun with orch's
    pinned copy (``orch-p0 checks run --agy <copy>``) records which one agy-home-carryover
    saw. Until then the PATH agy is accepted too, but only with the same bytes as the
    launched file (so the same version; one updated to another version is refused)."""
    if text is None:
        return "absent"
    m = _AGENTAPI_RE.fullmatch(text)
    if m is None:
        return "not_wrapper"
    named = m.group(1)
    exe = launch.argv[0] if launch.argv else ""
    if not exe or not os.path.isabs(exe):
        return "no_launch_exe"
    if named == exe:
        return "launch_exe"
    real = os.path.realpath(exe)
    if named == real:
        return "launch_exe_realpath"
    # The PATH agy as a lookup gives it (a symlink, say) or its real path; bytes compared
    # through links (``_same_bytes`` stats with them followed).
    found = shutil.which(HARNESS, path=launch.env.get("PATH") or "")
    path_agy = (found, os.path.realpath(found)) if found and os.path.isabs(found) else ()
    if named in path_agy and _same_bytes(named, real):
        return "path_agy_same_bytes"
    return "other_file"


def _check_agentapi(launch: Launch, text: str) -> list[Problem]:
    """bin/agentapi after the run (or before a launch, after the scrub): absent or agy's
    own wrapper for this launch (``agentapi_kind``). The detail never holds the file's text
    (it may not be agy's)."""
    kind = agentapi_kind(launch, text)
    if kind == "absent" or kind in AGENTAPI_OK_KINDS:
        return []
    return [Problem(code=pc.HOME_FILE_UNSAFE, detail=_AGENTAPI_PROBLEMS[kind])]


#: ``_same_bytes`` answers by both files' identity (path, device, inode, size, mtime).
_SAME_BYTES: dict[tuple[Any, ...], bool] = {}
_SAME_BYTES_MAX = 64


def _same_bytes(a: str, b: str) -> bool:
    """Whether the regular files ``a`` and ``b`` hold the same bytes (size, then SHA-256),
    remembered per pair of file identities so a launch hashes an unchanged pair once."""
    try:
        sa, sb = os.stat(a), os.stat(b)
    except OSError:
        return False
    if not (stat.S_ISREG(sa.st_mode) and stat.S_ISREG(sb.st_mode)) or sa.st_size != sb.st_size:
        return False
    key = tuple((p, s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns) for p, s in ((a, sa), (b, sb)))
    hit = _SAME_BYTES.get(key)
    if hit is None:
        try:
            hit = _sha256(a) == _sha256(b)
        except OSError:
            return False
        if len(_SAME_BYTES) >= _SAME_BYTES_MAX:
            _SAME_BYTES.clear()
        _SAME_BYTES[key] = hit
    return hit


def _sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


def _check_rules_file(text: str, *, hooks: bool) -> list[Problem]:
    """config.json (shared permission rules) or hooks.json of the login home: no allow
    rules, no hooks. Shapes are P0-CONFIRM (1.5.24 strings), so anything that is not a
    JSON object is refused and hooks count as present when any value is non-empty.
    An empty or blank file holds no rules (agy creates such files itself)."""
    if not text.lstrip("\ufeff").strip():
        return []
    try:
        obj = _loads(text.lstrip("\ufeff"))
    except ValueError as exc:
        return [Problem(code=pc.SETTINGS_INVALID, detail=str(exc)[:200])]
    if not isinstance(obj, dict):
        return [Problem(code=pc.SETTINGS_INVALID, detail="not a JSON object")]
    if hooks:
        present = sorted(k for k, v in obj.items() if v not in (None, "", [], {}))
        return (
            [Problem(code=pc.HOME_FILE_UNSAFE, detail=f"hooks: {', '.join(present)}"[:200])]
            if present
            else []
        )
    allow = _allow_rules(obj)
    return [Problem(code=pc.PERMISSIONS_ALLOW_NOT_EMPTY, detail=str(allow)[:200])] if allow else []


def _launch_role(launch: Launch, mode: str | None) -> Role | None:
    """``launch.role``; for a hand-built Launch without one, the old inference.

    Fallback: only the commander gets the orch MCP server (§16.8), a writing mode
    means R1, plan mode means R0. None when nothing tells.
    """
    if launch.role is not None:
        return launch.role
    if launch.expected_mcp == frozenset({"orch"}):
        return Role.COMMANDER
    if mode in WRITE_MODES:
        return Role.R1
    if mode in (None, MODE_PLAN):
        return Role.R0
    return None


_ORCH_TOOL_RE = re.compile(r"^(?:mcp[_(]{1,2})?_?orch(?:[/_.:]|__)", re.IGNORECASE)


def _is_orch_tool(name: str) -> bool:
    # P0-CONFIRM: how agy names MCP tools in init (orch/x, orch_x, mcp_orch_x, mcp(orch/x)).
    return bool(_ORCH_TOOL_RE.match(name))


def _norm_mode(value: Any) -> str | None:
    if not isinstance(value, str) or not value.strip():
        return None
    v = value.strip().lower().replace("_", "-")
    for prefix in ("agent-mode-", "cli-agent-mode-", "mode-"):
        if v.startswith(prefix):
            v = v[len(prefix) :]
    return {"acceptedits": MODE_ACCEPT_EDITS, "accept-edit": MODE_ACCEPT_EDITS}.get(v, v)


def _norm_name(value: str) -> str:
    return re.sub(r"[\s_]+", "-", value.strip().lower())


#: ``Init.sandbox`` values that mean commands would run unsandboxed (§7.1).
SANDBOX_OFF_STATES = frozenset({"unavailable", "disabled"})
_SANDBOX_WORDS = {
    "on": "enabled",
    "true": "enabled",
    "off": "disabled",
    "false": "disabled",
    "not_available": "unavailable",
    "not-available": "unavailable",
}


def _sandbox_state(obj: Mapping[str, Any]) -> str | None:
    """Sandbox state reported in init, normalized for ``Init.sandbox``.

    P0-CONFIRM: the init field name and shape. 1.5.24 strings have
    SandboxStatus{available, unavailable_reason}; "sandbox_available",
    "sandbox_status" and "sandbox" are all read. None when none is present.
    """
    flag = obj.get("sandbox_available")
    if isinstance(flag, bool):
        return "available" if flag else "unavailable"
    status = obj.get("sandbox_status") or obj.get("sandbox")
    if isinstance(status, bool):
        return "enabled" if status else "disabled"
    if isinstance(status, str) and status.strip():
        word = status.strip().lower()
        return _SANDBOX_WORDS.get(word, word)
    if isinstance(status, dict):
        if status.get("available") is False:
            return "unavailable"
        if isinstance(status.get("enabled"), bool):
            return "enabled" if status["enabled"] else "disabled"
        if status.get("available") is True:
            return "available"
    return None


# ---------------------------------------------------------------- stdout

_TERMINAL_STATES = frozenset(
    {
        "done",
        "completed",
        "complete",
        "success",
        "succeeded",
        "error",
        "failed",
        "canceled",
        "cancelled",
        "denied",
    }
)
_ERROR_STATES = frozenset({"error", "failed", "canceled", "cancelled", "denied"})


def _parse_stdout(line: str) -> list[Event]:
    text = line.strip()
    if not text:
        return []
    try:
        obj = json.loads(text)
    except ValueError:
        return [Unknown(harness=HARNESS, raw=line)]
    if not isinstance(obj, dict):
        return [Unknown(harness=HARNESS, raw=obj)]
    # 1.5.25 (paid P0 recordings): {"event": "init", "conversation_id": ..., "init": {...}}
    # and {"event": "result", "result": {...}}: the payload sits under the event's name.
    # A flat line (the 1.5.24 guess, the synthetic fixtures) is read too.
    kind = obj.get("type") if isinstance(obj.get("type"), str) else obj.get("event")
    nested = obj.get(kind) if isinstance(kind, str) else None
    body = {**obj, **nested} if isinstance(nested, dict) else obj
    if kind == "init":
        return [_init(body, raw=obj)]
    if kind == "step_update":
        return _step(obj)
    if kind == "result":
        result = _result(body, raw=obj)
        return [result, *_result_auth_error(body, obj)]
    return [Unknown(harness=HARNESS, raw=obj)]


def _str(obj: Mapping[str, Any], *keys: str) -> str | None:
    for k in keys:
        v = obj.get(k)
        if isinstance(v, str) and v:
            return v
    return None


def _int(value: Any) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _names(value: Any) -> tuple[str, ...]:
    if isinstance(value, dict):
        return tuple(str(k) for k in value)
    if not isinstance(value, list):
        return ()
    out = []
    for item in value:
        if isinstance(item, str):
            out.append(item)
        elif isinstance(item, dict) and isinstance(item.get("name"), str):
            out.append(item["name"])
    return tuple(out)


def _mcp_servers(value: Any) -> tuple[McpServer, ...]:
    if isinstance(value, dict):
        return tuple(
            McpServer(
                name=str(k),
                status=v if isinstance(v, str) else _str(v, "status") if isinstance(v, dict) else None,
            )
            for k, v in value.items()
        )
    if not isinstance(value, list):
        return ()
    out = []
    for item in value:
        if isinstance(item, str):
            out.append(McpServer(name=item))
        elif isinstance(item, dict) and isinstance(item.get("name"), str):
            out.append(McpServer(name=item["name"], status=_str(item, "status")))
    return tuple(out)


def _init(obj: dict[str, Any], *, raw: Any = None) -> Init:
    return Init(
        harness=HARNESS,
        raw=obj if raw is None else raw,
        session_id=_str(obj, "conversation_id", "session_id"),
        cli_version=_str(obj, "version", "cli_version"),
        model=_str(obj, "model"),
        permission_mode=_str(obj, "permission_mode", "agent_mode", "mode"),
        tools=_names(obj.get("tools")),
        mcp_servers=_mcp_servers(obj.get("mcp_servers")),
        cwd=_str(obj, "cwd", "workspace"),
        sandbox=_sandbox_state(obj),
    )


def _norm_state(value: Any) -> str | None:
    if not isinstance(value, str):
        return None
    v = value.lower()
    return v.rsplit("status_", 1)[-1] if "status_" in v else v


def _step(obj: dict[str, Any]) -> list[Event]:
    payload = obj.get("step_update") if isinstance(obj.get("step_update"), dict) else obj
    state = _norm_state(payload.get("status") or payload.get("state"))
    events: list[Event] = []
    # 1.5.25 (paid P0 recordings) streams the answer as "text_delta" chunks on
    # agent_response steps, empty chunks included; "delta" is the 1.5.24 guess.
    delta = _str(payload, "text_delta", "delta")
    if delta is not None:
        events.append(Text(harness=HARNESS, raw=obj, text=delta))
    elif isinstance(payload.get("text"), str) and payload["text"]:
        # P0-CONFIRM: assumed to be a complete chunk, not the text so far.
        events.append(Text(harness=HARNESS, raw=obj, text=payload["text"]))
    info = payload.get("tool_info")
    if isinstance(info, dict):
        step_id = payload.get("step_index", payload.get("step_id"))
        tool_id = _str(info, "id", "tool_call_id") or (str(step_id) if step_id is not None else None)
        # P0-CONFIRM: one update per state change; tool calls are emitted once, at a
        # terminal state, so turn counting sees each call once. No state: every update.
        if state is None or state in _TERMINAL_STATES:
            events.append(
                ToolUse(
                    harness=HARNESS,
                    raw=obj,
                    id=tool_id,
                    name=_str(info, "name", "tool_name") or "unknown",
                    input=info.get("parameters"),
                )
            )
            if state is not None:
                is_error = state in _ERROR_STATES or bool(info.get("error"))
                events.append(ToolResult(harness=HARNESS, raw=obj, tool_use_id=tool_id, is_error=is_error))
        return events
    if events:
        return events
    if state is not None and state not in _TERMINAL_STATES and payload.get("step_type"):
        return []  # progress of a step already understood; the raw line stays in the run log
    return [Unknown(harness=HARNESS, raw=obj)]


def _result_auth_error(body: Mapping[str, Any], raw: Any) -> list[Event]:
    """An ERROR result whose ``error`` says the login failed (1.5.25: "authentication failed
    or timed out", recorded with a fresh HOME): an AUTH error even when stderr is lost.
    Other result errors are left to stderr (AGY_ERROR) and the exit code: their text alone
    ("not_found: trajectory not found") would be misread as a missing model."""
    error = body.get("error")
    if (str(body.get("status") or "")).upper() != "ERROR" or not isinstance(error, str):
        return []
    if not _NOT_LOGGED_IN.search(error):
        return []
    return [Error(harness=HARNESS, raw=raw, kind=ErrorKind.AUTH, source="stream", message=error[:300])]


def _result(obj: dict[str, Any], *, raw: Any = None) -> Result:
    finished = _str(obj, "finished_reason")  # omitted when the turn finished normally
    status = (_str(obj, "status") or "").upper()
    usage_obj = obj.get("usage")
    usage = None
    if isinstance(usage_obj, dict):
        # P0-CONFIRM: whether output_tokens includes thinking_tokens and
        # input_tokens includes cache_read_tokens. Kept as reported.
        usage = Usage(
            input_tokens=_int(usage_obj.get("input_tokens")) or 0,
            output_tokens=_int(usage_obj.get("output_tokens")) or 0,
            cache_read_tokens=_int(usage_obj.get("cache_read_tokens")) or 0,
            thinking_tokens=_int(usage_obj.get("thinking_tokens")) or 0,
        )
    denied = obj.get("denied_actions")
    structured = obj.get("structured_output")
    if isinstance(structured, str):
        try:
            structured = json.loads(structured)
        except ValueError:
            pass
    return Result(
        harness=HARNESS,
        raw=obj if raw is None else raw,
        is_error=status == "ERROR" or finished is not None,
        subtype=finished,
        num_turns=_int(obj.get("num_turns")),
        usage=usage,
        served_models=(),  # agy never reports the serving model (§1.7)
        cost_usd=None,
        denials=tuple(denied) if isinstance(denied, list) else (),
        text=_str(obj, "result", "response", "text"),
        structured=structured,
    )


# ---------------------------------------------------------------- stderr

_AGY_ERROR = "AGY_ERROR:"
_TIMEOUT_LINE = re.compile(r"\[agy\] print timeout after")
#: Not logged in. 1.5.25 with a fresh HOME (paid P0 recordings): "Authentication required.
#: Please visit the URL to log in:" (print mode, then a 60 s wait for an OAuth code),
#: "Error: authentication required. Run 'agy' to log in, then retry." (stream-json input),
#: then "Error: authentication timed out." / "authentication interrupted." and
#: "error: authentication failed or timed out".
_NOT_LOGGED_IN = re.compile(
    r"not logged in and no controlling terminal|not signed in|authentication required"
    r"|run 'agy' to log in|authentication (?:failed or )?timed out|authentication interrupted",
    re.IGNORECASE,
)
#: The login prompt itself: seen on stderr, the run is stopped at once (``login_prompt``).
LOGIN_PROMPT_RE = re.compile(
    r"authentication required|please visit the url to log in|run 'agy' to log in"
    r"|waiting for authentication|accounts\.google\.com/o/oauth2",
    re.IGNORECASE,
)
#: agy keeps running in another mode when the terminal sandbox is missing (1.5.24 strings:
#: "--mode %s is unavailable (terminal sandbox unavailable), continuing in the default
#: mode", "'auto' mode unavailable: terminal sandbox is not available"). Our launch is not
#: in effect: harness drift (§5, §7.1). P0-CONFIRM: exact wording on a host without one.
_SANDBOX_FALLBACK = re.compile(
    r"is unavailable \(terminal sandbox unavailable\)|terminal sandbox is not available", re.IGNORECASE
)

_GRPC_NAMES = {
    3: "INVALID_ARGUMENT",
    4: "DEADLINE_EXCEEDED",
    5: "NOT_FOUND",
    7: "PERMISSION_DENIED",
    8: "RESOURCE_EXHAUSTED",
    9: "FAILED_PRECONDITION",
    13: "INTERNAL",
    14: "UNAVAILABLE",
    16: "UNAUTHENTICATED",
}


def _parse_stderr(text: str) -> list[Event]:
    """AGY_ERROR lines and CLI notices only. Never model text (§4.4)."""
    events: list[Event] = []
    timeout_seen = False
    for line in text.splitlines():
        idx = line.find(_AGY_ERROR)
        if idx >= 0:
            payload_text = line[idx + len(_AGY_ERROR) :].strip()
            try:
                payload: Any = json.loads(payload_text)
            except ValueError:
                payload = payload_text
            kind, http, message = classify_agy_error(payload)
            if kind is ErrorKind.TIMEOUT:
                if timeout_seen:
                    continue
                timeout_seen = True
            events.append(
                Error(
                    harness=HARNESS, raw=line, kind=kind, source="stderr", http_status=http, message=message
                )
            )
        elif _TIMEOUT_LINE.search(line):
            if not timeout_seen:
                timeout_seen = True
                events.append(
                    Error(
                        harness=HARNESS,
                        raw=line,
                        kind=ErrorKind.TIMEOUT,
                        source="stderr",
                        message=line.strip(),
                    )
                )
        elif UPGRADE_REQUIRED_RE.search(line):
            # §4.7: a vendor-forced upgrade (P0-CONFIRM wording, see UPGRADE_REQUIRED_RE).
            events.append(
                Error(
                    harness=HARNESS,
                    raw=line,
                    kind=ErrorKind.UPGRADE_REQUIRED,
                    source="stderr",
                    message=line.strip(),
                )
            )
        elif _SANDBOX_FALLBACK.search(line):
            events.append(
                Error(
                    harness=HARNESS, raw=line, kind=ErrorKind.HARNESS, source="stderr", message=line.strip()
                )
            )
        elif _NOT_LOGGED_IN.search(line):
            # 1.5.25 wording recorded (see _NOT_LOGGED_IN); the URL line after it is not kept.
            events.append(
                Error(harness=HARNESS, raw=line, kind=ErrorKind.AUTH, source="stderr", message=line.strip())
            )
    return events


def _flatten(payload: Any) -> str:
    if isinstance(payload, dict):
        return " ".join(_flatten(v) for v in payload.values())
    if isinstance(payload, list):
        return " ".join(_flatten(v) for v in payload)
    return "" if payload is None or isinstance(payload, bool) else str(payload)


def _has(text: str, *needles: str) -> bool:
    return any(n in text for n in needles)


def classify_agy_error(payload: Any) -> tuple[ErrorKind, int | None, str]:
    """Map one AGY_ERROR payload to (kind, http status, short message) (§4.4, §5).

    Fields seen in 1.5.24 strings: short_error, retryable, error_id, tasks. The
    status and code field names are P0-CONFIRM, so several spellings are read.
    """
    obj = payload if isinstance(payload, dict) else {}
    message = (_str(obj, "short_error", "message", "error") or _flatten(payload)).strip()[:500]
    http: int | None = None
    canonical = ""
    for key in ("http_status", "http_code", "status_code", "httpStatus", "code", "grpc_code", "status"):
        v = obj.get(key)
        if _int(v) is not None:
            if 100 <= v <= 599 and http is None:
                http = v
            elif 0 <= v <= 16 and not canonical:
                canonical = _GRPC_NAMES.get(v, "")
        elif isinstance(v, str) and v.isupper() and not canonical:
            canonical = v
    text = _flatten(payload).lower()
    if http is None:
        m = re.search(r"\b(?:http|status|code)[ :=]*([45]\d\d)\b|\(([45]\d\d)\)", text)
        if m is None and not obj:  # plain-text payload: a bare status number is all there is
            m = re.search(r"(?<![\w.-])([45]\d\d)(?![\w.-])", text)
        if m:
            http = int(next(g for g in m.groups() if g))
    up = canonical.upper() + " " + text.upper()

    if "tasks" in obj or _has(text, "print timeout", "print_timeout", "print-timeout"):
        kind = ErrorKind.TIMEOUT
    elif _has(text, "credits balance", "out of credits", "ai credits"):
        kind = ErrorKind.CREDITS_REQUIRED
    elif _has(text, "prepaid", "spend cap", "spend-cap", "billing"):
        kind = ErrorKind.BILLING
    elif _has(
        text, "exhausted your quota", "quota exhausted", "quota exceeded", "weekly quota", "usage limit"
    ):
        kind = ErrorKind.QUOTA
    elif http == 429 or "RESOURCE_EXHAUSTED" in up or _has(text, "rate limit", "too many requests"):
        kind = ErrorKind.RATE_LIMIT
    elif (
        http in (401, 403)
        or _has(up, "UNAUTHENTICATED", "PERMISSION_DENIED")
        or _has(text, "not logged in", "not signed in", "authentication", "sign in again")
    ):
        kind = ErrorKind.AUTH
    elif http == 404 or "NOT_FOUND" in up or _has(text, "model not found", "unknown model"):
        kind = ErrorKind.MODEL_NOT_FOUND
    elif _has(text, "safety", "content policy", "prohibited_content", "prohibited content", "recitation"):
        kind = ErrorKind.CONTENT_BLOCKED
    elif (http is not None and http >= 500) or _has(up, "UNAVAILABLE", "INTERNAL", "DEADLINE_EXCEEDED"):
        kind = ErrorKind.SERVER
    elif _has(
        text,
        "connection refused",
        "connection reset",
        "no such host",
        "dial tcp",
        "network is unreachable",
        "tls handshake",
        "i/o timeout",
    ):
        kind = ErrorKind.NETWORK
    elif http == 400 or _has(up, "INVALID_ARGUMENT", "FAILED_PRECONDITION"):
        kind = ErrorKind.INVALID_REQUEST
    else:
        kind = ErrorKind.UNKNOWN
    return kind, http, message


def exit_code_events(code: int, saw_result: bool, *, saw_agy_error: bool = False) -> list[Event]:
    """Events implied by the exit code alone (§1.5, §1.6, §7.2).

    Exit 0 with ``denied_actions`` is handled by the Result, not here.
    """

    def err(kind: ErrorKind, message: str) -> list[Event]:
        return [Error(harness=HARNESS, raw=code, kind=kind, source="exit", message=message)]

    if code == 0:
        return [] if saw_result else err(ErrorKind.UNKNOWN, "exit 0 without a result event")
    if saw_agy_error:
        return []  # stderr already explained it
    if code == 3:
        return err(ErrorKind.UNKNOWN, "exit 3 without AGY_ERROR")
    if code == 2:
        # agy refused our argv (print-mode usage error, unknown flag): harness drift (§5).
        return err(ErrorKind.HARNESS, "exit 2: print-mode usage error")
    return err(ErrorKind.UNKNOWN, f"exit {code}")


# ---------------------------------------------------------------- agy usage


#: ``agy usage --output-format json``, agy 1.5.25 (paid P0 run 2026-12-07, recorded in
#: tests/fixtures/recorded/agy/agy-usage-shape.jsonl): one result envelope
#: ``{conversation_id, status: "SUCCESS", response: <text table>, duration_seconds,
#: num_turns, usage, command: {name: "usage", data: {description, groups: [{name,
#: description: "Models within this group: A, B", buckets: [{id, name, description,
#: window: "weekly" | "5h", remaining_fraction: 0..1, reset_time: ISO-8601 UTC}]}]}}}``.
#: The guessed 1.5.24 shape (top-level ``groups``, ``remaining_percentage``) is no longer
#: read: an answer without the envelope is unreadable.
USAGE_COMMAND = "usage"
USAGE_OK_STATUS = "SUCCESS"
#: P0-CONFIRM (1.5.25 wording): the group description is display text; its list of
#: model display names is what maps models to groups.
_GROUP_MODELS_RE = re.compile(r"models within this group\s*:\s*(.+)", re.I | re.S)


def _window_name(name: str) -> str:
    n = name.strip().lower().replace("_", "-").replace(" ", "-")
    if n in ("5-hour", "5h", "five-hour", "5-hours", "five-hours", "5-hr"):
        return "five_hour"
    if n in ("weekly", "week", "7-day", "7d", "seven-day"):
        return "weekly"
    return name


def _reset_epoch(value: Any) -> float | None:
    """``reset_time`` (ISO-8601, or epoch seconds) -> epoch seconds; the epoch itself
    (1970-01-01T00:00:00Z, an unused window in 1.5.25) and anything unreadable -> None."""
    out: float | None = None
    try:
        if _int(value) is not None or isinstance(value, float):
            out = float(value)  # an int too large for a float raises OverflowError
        elif isinstance(value, str) and value:
            out = datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()
    except (ValueError, OverflowError, OSError):
        return None
    if out is None or out != out or out <= 0:  # NaN, unset or before the epoch
        return None
    return out


def _fraction(value: Any) -> float | None:
    """``remaining_fraction`` -> 0.0..1.0; anything else (a string, a bool, a percentage,
    NaN) -> None, so no headroom is assumed from it."""
    if isinstance(value, bool) or not isinstance(value, int | float):
        return None
    # Compared before float(): an int too large for a float would raise OverflowError.
    return float(value) if 0 <= value <= 1 else None


def _group_models(description: Any) -> tuple[str, ...]:
    if not isinstance(description, str):
        return ()
    m = _GROUP_MODELS_RE.search(description)
    if m is None:
        return ()
    names = (part.strip().rstrip(".").strip() for part in m[1].split(","))
    return tuple(n for n in names if n)


def _usage_envelope(obj: Any) -> Mapping[str, Any] | None:
    """The ``command.data`` of a successful ``agy usage`` envelope, else None."""
    if not isinstance(obj, dict):
        return None
    command = obj.get("command")
    if not isinstance(command, dict) or command.get("name") != USAGE_COMMAND:
        return None
    data = command.get("data")
    if not isinstance(data, dict) or not isinstance(data.get("groups"), list):
        return None
    return data


def parse_usage_groups(text: str) -> list[QuotaGroup]:
    """Parse ``agy usage --output-format json`` (``USAGE_COMMAND``'s envelope above).

    The whole text, or else its first line that holds the envelope. Raises ValueError
    when there is none or its ``status`` is present and not ``SUCCESS``. Inside, nothing
    raises: a group that is not an object is skipped; a bucket that is not an object is
    kept as an unreadable window ("unknown", remaining None), so its group gives no
    headroom; a missing or out-of-range ``remaining_fraction`` is None and a missing
    ``reset_time`` is None (fail closed: ``headroom`` assumes nothing from them).
    """
    obj: Any = None
    try:
        obj = json.loads(text)
    except ValueError:
        for line in text.splitlines():
            try:
                cand = json.loads(line)
            except ValueError:
                continue
            if _usage_envelope(cand) is not None:
                obj = cand
                break
    data = _usage_envelope(obj)
    if data is None:
        raise ValueError("unrecognized agy usage output")
    status = obj.get("status")
    if status is not None and status != USAGE_OK_STATUS:
        raise ValueError(f"agy usage status {str(status)[:40]!r}")
    out: list[QuotaGroup] = []
    for group in data["groups"]:
        if not isinstance(group, dict):
            continue
        gname = _str(group, "name") or ""
        raw_buckets = group.get("buckets")
        buckets = tuple(
            QuotaBucket(
                group=gname,
                window=_window_name(_str(b, "window", "name") or "unknown"),
                remaining=_fraction(b.get("remaining_fraction")),
                resets_at=_reset_epoch(b.get("reset_time")),
                raw=b,
            )
            if isinstance(b, dict)
            else QuotaBucket(group=gname, window="unknown", remaining=None, resets_at=None, raw=b)
            for b in (raw_buckets if isinstance(raw_buckets, list) else ())
        )
        out.append(QuotaGroup(name=gname, models=_group_models(group.get("description")), buckets=buckets))
    return out


def parse_usage(text: str) -> list[QuotaBucket]:
    """Every window of every group of ``agy usage --output-format json``
    (``parse_usage_groups``); ValueError when the answer is unreadable."""
    return [b for g in parse_usage_groups(text) for b in g.buckets]


#: ``agy models`` id: letters, digits, dots, dashes, underscores.
_MODEL_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*")


def parse_models(text: str) -> dict[str, str]:
    """``agy models`` (1.5.25, recorded in tests/fixtures/recorded/agy/agy-models.jsonl):
    one model per line, its id and display name ("Gemini 4 Neon (High)") separated by a
    tab; lines without a tab (a heading, a blank) are skipped. Returns id -> display name."""
    out: dict[str, str] = {}
    for line in text.splitlines():
        mid, sep, label = line.partition("\t")
        mid, label = mid.strip(), label.strip()
        if sep and label and _MODEL_ID_RE.fullmatch(mid):
            out.setdefault(mid, label)
    return out


def _slug(name: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


_LABEL_EFFORT_RE = re.compile(r"\s*\((?:" + "|".join(sorted(EFFORTS)) + r")\)\s*$", re.I)


def _model_keys(model: str, catalog: Mapping[str, str] | None) -> set[str]:
    """Slugs that name ``model`` in a group's model list: the id with and without a
    trailing effort ("-high"), and its ``agy models`` display name with and without one
    ("Gemini 4 Neon (High)" -> "gemini-4-neon")."""
    base = _slug(model)
    keys = {base}
    head, _, tail = base.rpartition("-")
    if head and tail in EFFORTS:
        keys.add(head)
    label = (catalog or {}).get(model.strip())
    if label:
        keys |= {_slug(label), _slug(_LABEL_EFFORT_RE.sub("", label))}
    keys.discard("")
    return keys


def group_for_model(
    groups: Sequence[QuotaGroup], model: str, catalog: Mapping[str, str] | None = None
) -> QuotaGroup | None:
    """The one group whose description lists ``model`` (§4.4 rule 9, §17.6).

    P1a-DEFAULT: names compare as slugs (lower case, other characters to "-"), the model
    by its id with or without a trailing effort, and by its ``agy models`` display name
    when ``catalog`` (``parse_models``) is given; the orchestrator models' ids do not
    spell their display names, so only the catalog maps them. No group or more than one:
    None (fail closed).
    """
    keys = _model_keys(model, catalog)
    hits = [g for g in groups if keys & {_slug(n) for n in g.models}]
    return hits[0] if len(hits) == 1 else None


def headroom(groups: Sequence[QuotaGroup], model: str, catalog: Mapping[str, str] | None = None) -> Headroom:
    """``model``'s quota from one ``agy usage`` answer (DN-12, §4.4 rule 9, §17.6).

    False when a window of its group is spent (remaining 0), with the latest reset among
    the spent ones. True only when every window of the group has a readable remaining
    above 0, with the window that has least left. None (no headroom assumed) when the
    model maps to no single group, the group has no window, or a window cannot be read.
    """
    group = group_for_model(groups, model, catalog)
    if group is None:
        return Headroom(left=None)
    if not group.buckets:
        return Headroom(left=None, group=group.name)
    spent = [b for b in group.buckets if b.remaining is not None and b.remaining <= 0.0]
    if spent:
        last = max(spent, key=lambda b: b.resets_at if b.resets_at is not None else float("-inf"))
        return Headroom(
            left=False, group=group.name, window=last.window, remaining=0.0, resets_at=last.resets_at
        )
    if any(b.remaining is None for b in group.buckets):
        return Headroom(left=None, group=group.name)
    low = min(group.buckets, key=lambda b: b.remaining if b.remaining is not None else 0.0)
    return Headroom(
        left=True, group=group.name, window=low.window, remaining=low.remaining, resets_at=low.resets_at
    )


#: A plain output line must say "login" in words to count as not logged in.
_AUTH_WORDS = re.compile(
    r"log(?:ged)?[ -]?in|sign(?:ed)?[ -]?in|unauthenticated|unauthori[sz]ed|authenticat", re.I
)


def classify_usage_run(code: int, stdout: str, stderr: str) -> tuple[str, str]:
    """One ``agy usage --output-format json`` run -> (state, reason) (§6.3, owner decision 5).

    state "ok": exit 0 with at least one quota bucket. "auth" (not logged in): a failed run
    whose output agy's own error rules read as an authentication error (an ``AGY_ERROR``
    line, the "not logged in" notice, or a plain line that says so in words). "error"
    (cannot tell): anything else, a network error or a bare status number included.
    ``reason`` is raw text (Korean where orch wrote it); callers redact and shorten it.
    One rule for the manager's check and the setup guide's.
    """
    if code == 0:
        try:
            buckets = parse_usage(stdout)
        except ValueError:
            return "error", "agy usage 출력을 읽지 못함"
        if not buckets:
            return "error", "agy usage가 사용량 정보를 주지 않음"
        return "ok", ""
    text = "\n".join(t for t in (stderr, stdout) if t)
    for e in AgyAdapter(protected_dirs=(), secret_paths=()).parse_stderr(text):
        if getattr(e, "kind", None) is ErrorKind.AUTH:
            return "auth", getattr(e, "message", "") or "로그인되어 있지 않음"
    lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
    for ln in lines:
        if _AUTH_WORDS.search(ln) and classify_agy_error(ln)[0] is ErrorKind.AUTH:
            return "auth", ln
    first = lines[0] if lines else ""
    return "error", f"종료 코드 {code}" + (f": {first}" if first else "")


def quota_left(
    groups: Sequence[QuotaGroup], model: str, catalog: Mapping[str, str] | None = None
) -> bool | None:
    """DN-12 (§4.4 rule 9): does ``agy usage`` show quota left for ``model``?
    ``headroom(...).left``: True, False (a window of its group is spent) or None
    (cannot tell; no headroom assumed)."""
    return headroom(groups, model, catalog).left


def usage_quota_left(
    code: int, stdout: str, stderr: str, model: str, catalog: Mapping[str, str] | None = None
) -> bool | None:
    """``quota_left`` from one ``agy usage --output-format json`` run; None unless the run
    is "ok" (``classify_usage_run``)."""
    state, _ = classify_usage_run(code, stdout, stderr)
    if state != "ok":
        return None
    return quota_left(parse_usage_groups(stdout), model, catalog)
