"""Antigravity CLI (``agy``) worker and commander adapter (DESIGN §1.9, §7.2, §16.8).

Pure, like every adapter: it builds argv/env/files, checks them before start,
and turns stream-json stdout and stderr into ``orch.types`` events. It never
spawns ``agy``.

Formats are modeled on agy 1.5.24 from its changelog and binary strings
(tests/fixtures/agy/SOURCES.md). Anything a paid P0 run must still confirm is
marked ``P0-CONFIRM`` and defaults to the safer choice.
"""

from __future__ import annotations

import json
import os
import re
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from types import MappingProxyType
from typing import Any, ClassVar

from orch import problem_codes as pc
from orch.adapters.base import (
    Capability,
    Credential,
    Launch,
    LaunchSpec,
    Role,
    parse_version,
    version_allowed,
)
from orch.envbuild import base_worker_env, finalize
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
TESTED_VERSIONS = "==1.5.24"
CREDENTIAL_KIND = "agy_os_login"  # the OS user's own Google login, no value (§6.3)
AUTOUPDATE_ENV: Mapping[str, str] = MappingProxyType({"AGY_CLI_DISABLE_AUTO_UPDATE": "true"})  # §4.7

# Files agy reads under HOME (1.5.24 strings, §7.2). Hashed during a run (§14 P0).
SETTINGS_REL = Path(".gemini/antigravity-cli/settings.json")
MCP_CONFIG_REL = Path(".gemini/config/mcp_config.json")
SHARED_CONFIG_REL = Path(".gemini/config/config.json")  # shared permission rules
HOOKS_REL = Path(".gemini/config/hooks.json")
WATCHED_REL = (SETTINGS_REL, MCP_CONFIG_REL, SHARED_CONFIG_REL, HOOKS_REL)

SETTINGS_FILE = "agy-settings.json"  # in state_dir, passed to --settings
LOG_FILE = "agy.log"  # in state_dir, passed to --log-file

MODE_PLAN = "plan"
MODE_ACCEPT_EDITS = "accept-edits"
#: R1 stays on accept-edits until P0 measures auto mode's quota use (§7.2).
ALLOWED_MODES = frozenset({MODE_PLAN, MODE_ACCEPT_EDITS})
#: Modes that can write; they must run with --sandbox (§7.1).
WRITE_MODES = frozenset({MODE_ACCEPT_EDITS, "auto"})
# P0-CONFIRM: plan mode for the commander assumes it still allows orch MCP calls.
# If it blocks them, switch to accept-edits; the deny rules below stay.
COMMANDER_MODE = MODE_PLAN
#: The ``--mode`` each role runs in (§7.2, §16.8). precheck and check_init expect it.
ROLE_MODE: Mapping[Role, str] = MappingProxyType(
    {Role.R0: MODE_PLAN, Role.R1: MODE_ACCEPT_EDITS, Role.COMMANDER: COMMANDER_MODE}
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
#: defense in depth, and the commander's allow list stays empty (orch MCP calls unconfirmed).
LOCKDOWN_DENY = ("command(*)", "write_file(*)", "read_url(*)", "execute_url(*)")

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
    commander_tool_lock="settings_permissions_deny+dedicated_home",  # §16.8, P0 lock test
    halts_without_sandbox=False,  # runs unsandboxed where user namespaces are blocked (§7.1)
    cache_ttl_s=300,  # assumed 5 min until measured (§16.8)
    catalog_cmd=("models",),  # P0-CONFIRM: output format; 1.5.24 `models --help` has no --output-format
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
)


@dataclass(frozen=True, kw_only=True)
class QuotaBucket:
    """One window of one quota group from ``agy usage`` (§1.6, §17.6)."""

    group: str
    window: str  # "five_hour" | "weekly" | the name as reported
    remaining: float | None  # 0.0 to 1.0
    resets_at: float | None  # epoch seconds
    raw: Any = field(default=None, repr=False, compare=False)


class AgyAdapter:
    """``agy`` worker (R0, R1) and commander adapter.

    ``home_mode`` (P0-CONFIRM, §7.2): "empty" gives each attempt its own HOME with
    manager-written settings.json and mcp_config.json; "user" runs workers in the
    logged-in OS user's HOME, writes nothing there and only watches its files.
    The commander always gets a dedicated HOME (§16.8).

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
        home_mode: str = "empty",
        user_home: Path | None = None,
        allow_google_ai_credits: bool = False,
        protected_dirs: Sequence[Path] | None = None,
        secret_paths: Sequence[Path] = (),
    ) -> None:
        if home_mode not in ("empty", "user"):
            raise ValueError(f"home_mode must be 'empty' or 'user', not {home_mode!r}")
        self.home_mode = home_mode
        self.user_home = user_home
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
        dedicated_home = role is Role.COMMANDER or self.home_mode == "empty"
        home = spec.home if dedicated_home else self._user_home(spec)
        if not dedicated_home and spec.mcp_servers:
            raise ValueError("home_mode 'user' cannot deliver MCP servers without touching the user's files")

        settings_text = _dump(self._settings(spec))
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
            "--mode",
            mode,
            "--model",
            spec.model,
        ]
        if spec.effort:
            argv += ["--effort", spec.effort]
        if role is not Role.COMMANDER:
            # §7.2 worker command line. P0-CONFIRM: that the sandbox really turns on
            # and that --mode plan with --sandbox does not fall back to the default mode.
            argv.append("--sandbox")
            if spec.json_schema:
                argv += ["--json-schema", spec.json_schema]

        files: dict[Path, str] = {settings_path: settings_text}
        if dedicated_home:
            # P0-CONFIRM: whether --settings merges with or replaces the disk file.
            # Writing the same content to disk makes the answer irrelevant here.
            # P0-CONFIRM: that agy does not rewrite these files itself during a run,
            # which would trip the hash watch (§14 P0).
            files[home / SETTINGS_REL] = settings_text
            files[home / MCP_CONFIG_REL] = _dump(
                {"mcpServers": {k: dict(v) for k, v in spec.mcp_servers.items()}}
            )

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
            watched_files=tuple(home / rel for rel in WATCHED_REL),
            role=role,
            allowed_cli_versions=frozenset(spec.allowed_cli_versions),
        )

    def _user_home(self, spec: LaunchSpec) -> Path:
        if self.user_home is not None:
            return self.user_home
        home = spec.source_env.get("HOME")
        if not home:
            raise ValueError("home_mode 'user' needs user_home or HOME in source_env")
        return Path(home)

    def _settings(self, spec: LaunchSpec) -> dict[str, Any]:
        """Settings for this session (§7.2). Safety keys win over extra_settings."""
        s: dict[str, Any] = dict(spec.extra_settings)
        s.pop("agentMode", None)  # --mode decides
        # Explicit false by default (§12, §19.2); precheck checks the adapter's own gate.
        s["useG1Credits"] = spec.allow_google_ai_credits is True
        writes = spec.role in WRITE_ROLES
        protected = self._protected_for(spec.state_dir)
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
            if s.get("toolPermission") == "always-proceed":
                del s["toolPermission"]
            s["permissions"] = {"allow": allow, "deny": [*LOCKDOWN_DENY, *deny]}
        return s

    def _protected_for(self, state_dir: str | os.PathLike[str]) -> list[Path]:
        out: list[Path] = []
        for d in (*self.protected_dirs, _abs(state_dir), *self.secret_paths):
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
        if not mode:
            problems.append(Problem(code=pc.MISSING_MODE, detail="1.5.7+ defaults -p to auto (§7.2)"))
        elif mode not in ALLOWED_MODES:
            problems.append(Problem(code=pc.MODE_NOT_ALLOWED, detail=mode))
        if mode and launch.role is not None and mode != ROLE_MODE[launch.role]:
            problems.append(
                Problem(
                    code=pc.ROLE_MODE_MISMATCH,
                    detail=f"{launch.role.value} needs --mode {ROLE_MODE[launch.role]}, launch sets {mode}",
                )
            )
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
        """Check a settings.json agy will read from disk (home_mode "user", §1.1).

        The caller reads the file; this stays pure.
        """
        return self._check_settings(text, role=None, written=False)

    def _check_settings(
        self, text: str, *, role: Role | None, written: bool, launch: Launch | None = None
    ) -> list[Problem]:
        try:
            obj = json.loads(text.lstrip("\ufeff"))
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
        if allow and (not isinstance(allow, list) or not set(allow) <= reopen):
            problems.append(Problem(code=pc.PERMISSIONS_ALLOW_NOT_EMPTY, detail=str(allow)[:200]))
        if role in SANDBOXED_ROLES and obj.get("enableTerminalSandbox") is not True:
            problems.append(Problem(code=pc.TERMINAL_SANDBOX_OFF))
        if role in WRITE_ROLES and obj.get("toolPermission") != "proceed-in-sandbox":
            problems.append(Problem(code=pc.TOOL_PERMISSION, detail=str(obj.get("toolPermission"))))
        missing: list[str] = []
        if role in LOCKDOWN_ROLES:
            missing += [r for r in LOCKDOWN_DENY if r not in deny]
        settings_arg = _flag_value(launch.argv, "--settings") if launch is not None else None
        if settings_arg:
            # §19.1: every role's file tools are denied the control and state dirs.
            # write_file(*) already covers the write rules for read-only roles.
            writes = role in WRITE_ROLES and "write_file(*)" not in deny
            required = _protected_rules(self._protected_for(Path(settings_arg).parent), writes=writes)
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
        want_mode = ROLE_MODE[launch.role] if launch.role is not None else flags.get("--mode")
        got_mode = _norm_mode(init.permission_mode)
        # agy silently falls back to the default mode when the sandbox is missing (§7.1).
        if got_mode is None:
            problems.append(Problem(code=pc.INIT_PERMISSION_MODE_MISSING))
        elif want_mode and got_mode != want_mode:
            problems.append(Problem(code=pc.PERMISSION_MODE_MISMATCH, detail=f"{got_mode} != {want_mode}"))
        want_model = flags.get("--model")
        # P0-CONFIRM: init.model may be a display name; compared loosely.
        if init.model and want_model and _norm_name(init.model) != _norm_name(want_model):
            problems.append(Problem(code=pc.MODEL_MISMATCH, detail=f"{init.model} != {want_model}"))
        extra_mcp = sorted({s.name for s in init.mcp_servers} - launch.expected_mcp)
        if extra_mcp:
            problems.append(Problem(code=pc.MCP_NOT_ALLOWED, detail=", ".join(extra_mcp)))
        if launch.expected_tools is not None and init.tools and set(init.tools) != launch.expected_tools:
            problems.append(Problem(code=pc.TOOLS_MISMATCH, detail=", ".join(sorted(init.tools))[:300]))
        if role is Role.COMMANDER and init.tools:
            # P0-CONFIRM: if init lists denied built-ins too, the §14 lock test decides instead.
            builtin = sorted(t for t in init.tools if not _is_orch_tool(t))
            if builtin:
                problems.append(Problem(code=pc.COMMANDER_FORBIDDEN_TOOL, detail=", ".join(builtin)[:300]))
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


def _check_mcp_config(text: str, expected: frozenset[str]) -> list[Problem]:
    try:
        obj = json.loads(text.lstrip("\ufeff"))
        servers = obj.get("mcpServers", {})
        names = set(servers) if isinstance(servers, dict) else None
    except (ValueError, AttributeError):
        names = None
    if names is None:
        return [Problem(code=pc.MCP_CONFIG_INVALID)]
    if names != expected:
        return [Problem(code=pc.MCP_CONFIG_MISMATCH, detail=", ".join(sorted(names ^ expected)))]
    return []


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
    if mode == MODE_PLAN:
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
    # P0-CONFIRM: output discriminator key. Input uses "event"; "type" is tried first.
    kind = obj.get("type") if isinstance(obj.get("type"), str) else obj.get("event")
    if kind == "init":
        return [_init(obj)]
    if kind == "step_update":
        return _step(obj)
    if kind == "result":
        return [_result(obj)]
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


def _init(obj: dict[str, Any]) -> Init:
    return Init(
        harness=HARNESS,
        raw=obj,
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
    delta = payload.get("delta")
    if isinstance(delta, str) and delta:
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


def _result(obj: dict[str, Any]) -> Result:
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
        raw=obj,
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
_NOT_LOGGED_IN = re.compile(r"not logged in and no controlling terminal|not signed in", re.IGNORECASE)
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
        elif _SANDBOX_FALLBACK.search(line):
            events.append(
                Error(
                    harness=HARNESS, raw=line, kind=ErrorKind.HARNESS, source="stderr", message=line.strip()
                )
            )
        elif _NOT_LOGGED_IN.search(line):
            # P0-CONFIRM: exact headless not-logged-in wording and exit code.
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


def _window_name(name: str) -> str:
    n = name.strip().lower().replace("_", "-").replace(" ", "-")
    if n in ("5-hour", "5h", "five-hour", "5-hours", "five-hours", "5-hr"):
        return "five_hour"
    if n in ("weekly", "week", "7-day", "7d", "seven-day"):
        return "weekly"
    return name


def _epoch(value: Any) -> float | None:
    if _int(value) is not None or isinstance(value, float):
        return float(value)
    if isinstance(value, str) and value:
        try:
            return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()
        except ValueError:
            return None
    return None


def parse_usage(text: str) -> list[QuotaBucket]:
    """Parse ``agy usage --output-format json`` (or the first stream-json line with groups).

    P0-CONFIRM: field names past groups/buckets/remaining_percentage/reset_time, and
    that remaining_percentage runs 0 to 100. Raises ValueError on anything else.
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
            if isinstance(cand, dict) and "groups" in cand:
                obj = cand
                break
    if not isinstance(obj, dict) or not isinstance(obj.get("groups"), list):
        raise ValueError("unrecognized agy usage output")
    out: list[QuotaBucket] = []
    for group in obj["groups"]:
        if not isinstance(group, dict):
            continue
        gname = _str(group, "name", "group", "display_name", "label", "id") or "unknown"
        for bucket in group.get("buckets") or []:
            if not isinstance(bucket, dict):
                continue
            remaining: float | None = None
            pct = bucket.get("remaining_percentage")
            used = bucket.get("used_percentage")
            if isinstance(pct, int | float) and not isinstance(pct, bool):
                remaining = max(0.0, min(1.0, float(pct) / 100.0))
            elif isinstance(used, int | float) and not isinstance(used, bool):
                remaining = max(0.0, min(1.0, 1.0 - float(used) / 100.0))
            out.append(
                QuotaBucket(
                    group=gname,
                    window=_window_name(
                        _str(bucket, "name", "window", "bucket_name", "label", "id") or "unknown"
                    ),
                    remaining=remaining,
                    resets_at=_epoch(bucket.get("reset_time", bucket.get("resets_at"))),
                    raw=bucket,
                )
            )
    return out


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


_WORD_RE = re.compile(r"[a-z]+")


def quota_left(buckets: Sequence[QuotaBucket], model: str) -> bool | None:
    """DN-12 (§4.4 rule 9): does ``agy usage`` show quota left for ``model``?

    P0-CONFIRM: how groups map to models. P1a-DEFAULT: the groups whose name shares a
    word with the model name ("Gemini models" for gemini-3.1-pro). False when one of
    their buckets is spent (remaining 0), True when each of them with a known
    remaining has some left, None when no group matches or none says.
    """
    words = set(_WORD_RE.findall(model.lower()))
    mine = [b for b in buckets if words & set(_WORD_RE.findall(b.group.lower()))]
    known = [b.remaining for b in mine if b.remaining is not None]
    if not known:
        return None
    return all(r > 0.0 for r in known)


def usage_quota_left(code: int, stdout: str, stderr: str, model: str) -> bool | None:
    """``quota_left`` from one ``agy usage --output-format json`` run; None unless the run
    is "ok" (``classify_usage_run``)."""
    state, _ = classify_usage_run(code, stdout, stderr)
    if state != "ok":
        return None
    return quota_left(parse_usage(stdout), model)
