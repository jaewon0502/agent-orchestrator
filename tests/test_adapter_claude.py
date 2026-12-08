"""Tests for the Claude Code adapter (DESIGN §7.2, §16.8). Pure: no process is started."""

from __future__ import annotations

import dataclasses
import json
import uuid
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters import claude as cl
from orch.adapters.base import (
    Credential,
    Launch,
    LaunchSpec,
    Role,
    WorkerAdapter,
    flags_from_help,
    parse_version,
    version_in_range,
)
from orch.adapters.claude import ClaudeAdapter
from orch.classify import RunFacts, classify
from orch.types import (
    ApiRetry,
    Compaction,
    Error,
    ErrorKind,
    Init,
    McpServer,
    Outcome,
    RateLimit,
    RateStatus,
    Result,
    Text,
    ToolResult,
    ToolUse,
    Unknown,
    Usage,
)

FIX = Path(__file__).parent / "fixtures" / "claude"
HELP = (FIX / "recorded_help_2.1.336.txt").read_text()
#: Every real --help capture inside ``tested_versions`` (§4.7).
HELP_CAPTURES = ("recorded_help_2.1.336.txt", "recorded_help_2.1.337.txt")

# Fake paths only. Not under /tmp or /var, whose realpath gains a /private prefix on macOS.
EXE = "/orch-test/bin/claude"
WORK = Path("/orch-test/attempt-1/work")
CMD_WORK = Path("/orch-test/commander/work")
HOME = Path("/orch-test/attempt-1/home")
TMP = Path("/orch-test/attempt-1/tmp")
STATE = Path("/orch-test/state/attempt-1")
GITCFG = Path("/orch-test/state/gitconfig")
PROTECTED = (Path("/Users/u/.config/agent-orchestrator"), Path("/Users/u/.local/state/agent-orchestrator"))
#: The person's real home: R1's sandbox denies it (no tool dir exists under this fake path).
USER_HOME = Path("/Users/u")
TOKEN = "test-oauth-value-123"
MANAGER_KEY = "manager-env-key-should-not-leak"
MODEL = "claude-opus-5-5"
ORCH_TOOLS = ("mcp__orch__dispatch", "mcp__orch__report", "mcp__orch__status")
ORCH_MCP = {"orch": {"type": "stdio", "command": "/orch-test/bin/orch-mcp", "args": []}}
SOURCE_ENV = {
    "PATH": "/usr/bin:/bin",
    "LANG": "en_US.UTF-8",
    "HOME": "/Users/u",
    "SSH_AUTH_SOCK": "/orch-test/agent.sock",
    "ANTHROPIC_API_KEY": MANAGER_KEY,
    "CLAUDE_CODE_USE_BEDROCK": "1",
}
SETTINGS = STATE / "claude-settings.json"
MCP = STATE / "claude-mcp.json"


def adapter(**kw) -> ClaudeAdapter:
    kw.setdefault("protected_dirs", PROTECTED)
    kw.setdefault("user_home", USER_HOME)
    return ClaudeAdapter(**kw)


def spec(role: Role, **kw) -> LaunchSpec:
    base: dict = dict(
        role=role,
        exe=EXE,
        workdir=WORK,
        home=HOME,
        state_dir=STATE,
        tmpdir=TMP,
        git_config_global=GITCFG,
        model=MODEL,
        credential=Credential(kind="claude_oauth_token", value=TOKEN),
        source_env=SOURCE_ENV,
    )
    if role is Role.COMMANDER:
        base.update(workdir=CMD_WORK, mcp_servers=ORCH_MCP, tools=ORCH_TOOLS)
    else:
        base["prompt"] = "fix the failing test"
    base.update(kw)
    return LaunchSpec(**base)


def build(role: Role, adapter_kw: dict | None = None, **kw) -> Launch:
    return adapter(**(adapter_kw or {})).build_launch(spec(role, **kw))


def settings_of(launch: Launch) -> dict:
    path = Path(launch.argv[launch.argv.index("--settings") + 1])
    return json.loads(launch.files[path])


def codes(problems) -> list[str]:
    out = [p.code for p in problems]
    unknown = set(out) - pc.ALL
    assert not unknown, f"codes missing from orch.problem_codes: {unknown}"
    return out


def lines(name: str) -> list[str]:
    return (FIX / name).read_text().splitlines()


def parse_file(name: str) -> list:
    a = adapter()
    return [e for line in lines(name) for e in a.parse_stdout_line(line)]


def first_init(name: str) -> Init:
    ev = adapter().parse_stdout_line(lines(name)[0])
    assert len(ev) == 1 and isinstance(ev[0], Init)
    return ev[0]


def flags_in(argv) -> set[str]:
    out = set()
    for tok in argv[1:]:
        if tok == "--":
            break
        if tok.startswith("-"):
            out.add(tok)
    return out


# --------------------------------------------------------------------------- protocol, capability


def test_protocol_and_capability():
    a: WorkerAdapter = adapter()  # static check of the protocol shape
    assert a.harness == "claude" == ClaudeAdapter.capability.harness
    cap = ClaudeAdapter.capability
    assert cap.tested_versions == ">=2.1.336,<=2.1.337"
    assert dict(cap.autoupdate_env) == {"DISABLE_AUTOUPDATER": "1"}
    assert cap.auth_check_point == "init_event"
    assert cap.credential_delivery == "env:CLAUDE_CODE_OAUTH_TOKEN"
    assert cap.serving_model_visible is True
    assert cap.cache_ttl_s == 3600


@pytest.mark.parametrize("capture", HELP_CAPTURES)
def test_required_flags_are_in_recorded_help(capture):
    text = (FIX / capture).read_text()
    help_flags = flags_from_help(text)
    assert set(cl.REQUIRED_FLAGS) <= help_flags, set(cl.REQUIRED_FLAGS) - help_flags
    assert "--bare" in help_flags  # the help is real enough to show what we refuse
    assert "--max-turns" not in help_flags  # turn caps are the manager's job (§7.2)
    assert version_in_range(parse_version(text.splitlines()[0]), cl.CAPABILITY.tested_versions)


def test_tested_versions_bounds():
    rng = cl.CAPABILITY.tested_versions
    assert not version_in_range(parse_version("2.1.335"), rng)
    assert not version_in_range(parse_version("2.1.338"), rng)
    assert not version_in_range(parse_version("2.2.0"), rng)


def test_help_captures_differ_only_by_accept_program():
    old, new = ((FIX / c).read_text() for c in HELP_CAPTURES)
    assert flags_from_help(old) == flags_from_help(new)
    assert "accept-program" in new and "accept-program" not in old


@pytest.mark.parametrize(
    "launch_kw",
    [
        dict(role=Role.R0, effort="high", json_schema='{"type":"object"}'),
        dict(role=Role.R1, effort="xhigh"),
        dict(role=Role.R1, prompt=None, stream_input=True),
        dict(role=Role.COMMANDER, effort="max"),
    ],
)
def test_every_emitted_flag_is_required(launch_kw):
    role = launch_kw.pop("role")
    launch = build(role, adapter_kw={"safe_mode_roles": list(Role)}, **launch_kw)
    assert flags_in(launch.argv) <= set(cl.REQUIRED_FLAGS)


# --------------------------------------------------------------------------- build_launch: R1


def test_r1_argv():
    launch = build(Role.R1)
    assert launch.argv == (
        EXE,
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--model",
        MODEL,
        "--permission-prompts",
        "none",
        "--tools",
        "Bash,Read,Edit,Write,Glob,Grep",
        "--strict-mcp-config",
        "--mcp-config",
        str(MCP),
        "--settings",
        str(SETTINGS),
        "--setting-sources",
        "user",
        "--exclude-dynamic-system-prompt-sections",
        "--safe-mode",
        "--",
        "fix the failing test",
    )
    assert "--restricted" not in launch.argv
    assert "--permission-mode" not in launch.argv  # the scrub starts "default" anyway (§7.2)
    assert launch.cwd == WORK
    assert launch.stdin == "devnull"


def test_r1_env():
    env = dict(build(Role.R1).env)
    assert env == {
        "PATH": "/usr/bin:/bin",
        "LANG": "en_US.UTF-8",
        "HOME": str(HOME),
        "TMPDIR": str(TMP),
        "GIT_CONFIG_GLOBAL": str(GITCFG),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "PYTHONDONTWRITEBYTECODE": "1",
        "CLAUDE_CONFIG_DIR": str(STATE / "claude-config"),
        "CLAUDE_CODE_OAUTH_TOKEN": TOKEN,
        "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB": "1",
        "ENABLE_CLAUDEAI_MCP_SERVERS": "false",
        "CLAUDE_CODE_STARTUP_FAILURE_RESULTS": "1",
        "DISABLE_AUTOUPDATER": "1",
        # DN-06 (a): no CLAUDE.md and no auto memory for workers and judges either.
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
    }


def test_r1_files_and_expectations():
    launch = build(Role.R1)
    assert set(launch.files) == {SETTINGS, MCP}
    assert launch.watched_files == (SETTINGS, MCP)
    assert json.loads(launch.files[MCP]) == {"mcpServers": {}}
    s = settings_of(launch)
    assert s["disableClaudeAiConnectors"] is True
    perms = s["permissions"]
    assert perms["defaultMode"] == "default"
    assert perms["disableBypassPermissionsMode"] == "disable"
    # In "default" the allow rules are R1's lock: sandboxed Bash and edits in the workdir.
    assert perms["allow"] == ["Bash", f"Edit(/{WORK}/**)"]
    assert perms["blockWritesOutsideWorkingDirectories"] is True
    assert perms["deny"] == [
        "Read(//Users/u/.config/agent-orchestrator/**)",
        "Read(//Users/u/.local/state/agent-orchestrator/**)",
        f"Read(/{STATE}/**)",
        "Read(**/.git)",
        "Read(**/.git/**)",
        "Edit(**/.git)",
        "Edit(**/.git/**)",
    ]
    assert s["sandbox"] == {
        "enabled": True,
        "failIfUnavailable": True,
        "allowUnsandboxedCommands": False,
        "filesystem": {
            "allowWrite": [str(WORK), str(TMP)],
            "denyRead": [*(str(p) for p in PROTECTED), str(STATE), str(USER_HOME)],
            "allowRead": [str(WORK), str(TMP), str(HOME), str(GITCFG)],
        },
    }
    assert "env" not in s and "apiKeyHelper" not in s
    assert launch.expected_tools == frozenset(cl.R1_TOOLS)
    assert launch.expected_mcp == frozenset()
    assert launch.expected_auth_sources == frozenset({"none", "oauth"})


def test_r1_workdir_inside_protected_dir_gets_no_blanket_deny():
    state_root = PROTECTED[1]
    launch = build(
        Role.R1,
        workdir=state_root / "worktrees" / "a1",
        state_dir=state_root / "attempts" / "a1",
    )
    deny = settings_of(launch)["permissions"]["deny"]
    assert f"Read(/{PROTECTED[0]}/**)" in deny
    assert f"Read(/{state_root}/**)" not in deny
    # The attempt's own state dir does not hold the workdir, so it stays denied.
    assert f"Read(/{state_root / 'attempts' / 'a1'}/**)" in deny
    assert str(state_root) in settings_of(launch)["sandbox"]["filesystem"]["denyRead"]


def test_r1_stream_input_worker():
    launch = build(Role.R1, prompt=None, stream_input=True)
    assert launch.argv[1:4] == ("-p", "--input-format", "stream-json")
    assert "--" not in launch.argv
    assert "--replay-user-messages" not in launch.argv
    assert launch.stdin == "pipe"


def test_effort_and_custom_tools():
    launch = build(Role.R1, effort="high", tools=("Bash", "Read"))
    i = launch.argv.index("--effort")
    assert launch.argv[i + 1] == "high"
    assert launch.argv[launch.argv.index("--tools") + 1] == "Bash,Read"
    assert launch.expected_tools == frozenset({"Bash", "Read"})


def test_safe_mode_roles_option():
    assert "--safe-mode" not in build(Role.R1, adapter_kw={"safe_mode_roles": ()}).argv
    assert "--safe-mode" not in build(Role.COMMANDER).argv
    assert "--safe-mode" in build(Role.COMMANDER, adapter_kw={"safe_mode_roles": [Role.COMMANDER]}).argv


def test_default_protected_dirs_use_home(monkeypatch):
    monkeypatch.setenv("HOME", "/Users/u")
    assert ClaudeAdapter().protected_dirs == PROTECTED


def test_extra_settings_are_merged_and_rechecked():
    a = adapter()
    launch = a.build_launch(
        spec(Role.R1, extra_settings={"permissions": {"deny": ["WebFetch"]}, "model": "ignored-by-test"})
    )
    s = settings_of(launch)
    assert s["permissions"]["deny"][-1] == "WebFetch"
    assert "Read(**/.git)" in s["permissions"]["deny"]
    assert s["model"] == "ignored-by-test"
    assert a.precheck(launch) == []

    bad = a.build_launch(
        spec(
            Role.R1,
            extra_settings={
                "env": {"ANTHROPIC_BASE_URL": "https://x.invalid"},
                "apiKeyHelper": "/bin/echo",
                "hooks": {},
                "sandbox": {"enabled": False},
                "permissions": {"defaultMode": "bypassPermissions"},
            },
        )
    )
    assert sorted(codes(a.precheck(bad))) == [
        "role_mode_mismatch",  # R1 needs "default"; the merged file says bypassPermissions
        "sandbox_not_enforced",
        "settings_api_key_helper",
        "settings_bypass_mode",
        "settings_env_block",
        "settings_forbidden_key",
    ]


# --------------------------------------------------------------------------- build_launch: R0


def test_r0_argv_and_settings(tmp_path):
    schema_file = tmp_path / "verdict.schema.json"
    schema_file.write_text('{\n  "type": "object",\n  "properties": {"verdict": {"type": "string"}}\n}\n')
    launch = build(Role.R0, json_schema=str(schema_file), workdir=Path("/orch-test/attempt-2/snapshot"))
    argv = launch.argv
    assert "--permission-mode" not in argv  # the scrub starts "default" (cl.PERMISSION_MODE)
    assert "--restricted" in argv
    assert argv[argv.index("--tools") + 1] == "Read,Glob,Grep"
    assert "--safe-mode" in argv
    schema = argv[argv.index("--json-schema") + 1]
    assert schema == '{"properties":{"verdict":{"type":"string"}},"type":"object"}'
    assert argv[-2:] == ("--", "fix the failing test")
    s = settings_of(launch)
    assert s["permissions"]["defaultMode"] == "default"
    # Read, Glob and Grep inside the snapshot run in "default" without a rule.
    assert "sandbox" not in s and "allow" not in s["permissions"]
    assert launch.expected_tools == frozenset(cl.R0_TOOLS)
    assert adapter().precheck(launch) == []


def test_r0_refuses_write_tools():
    with pytest.raises(ValueError, match="read-only"):
        build(Role.R0, tools=("Read", "Bash"))


@pytest.mark.parametrize("schema", ["not json", "[1, 2]"])
def test_bad_json_schema(schema):
    with pytest.raises(ValueError):
        build(Role.R0, json_schema=schema)


# --------------------------------------------------------------------------- build_launch: commander


def test_commander_launch():
    launch = build(Role.COMMANDER)
    assert launch.argv == (
        EXE,
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--autocompact",
        "100000",
        "--model",
        MODEL,
        "--permission-prompts",
        "none",
        "--restricted",
        "--tools",
        "",
        "--disallowedTools",
        "Agent SendMessage ListAgents Monitor CronCreate WebFetch WebSearch",
        "--strict-mcp-config",
        "--mcp-config",
        str(MCP),
        "--settings",
        str(SETTINGS),
        "--setting-sources",
        "user",
        "--exclude-dynamic-system-prompt-sections",
    )
    assert launch.stdin == "pipe"
    assert launch.cwd == CMD_WORK
    assert launch.expected_tools == frozenset(ORCH_TOOLS)
    assert launch.expected_mcp == frozenset({"orch"})
    assert json.loads(launch.files[MCP]) == {"mcpServers": ORCH_MCP}
    s = settings_of(launch)
    assert s["permissions"]["defaultMode"] == "default"
    assert s["permissions"]["allow"] == sorted(ORCH_TOOLS)
    deny = s["permissions"]["deny"]
    assert {"Bash", "Write", "Edit", "Agent", "WebFetch", "Skill"} <= set(deny)
    assert set(deny) <= cl.COMMANDER_FORBIDDEN_TOOLS
    assert "sandbox" not in s
    env = dict(launch.env)
    for key, value in cl.COMMANDER_ENV.items():
        assert env[key] == value
    assert env["CLAUDE_CODE_PROMPT_CACHE_TTL"] == "1h"
    assert env["ENABLE_TOOL_SEARCH"] == "false"
    assert adapter().precheck(launch) == []


@pytest.mark.parametrize(
    "kw, match",
    [
        (dict(mcp_servers={**ORCH_MCP, "github": {}}), "orch"),
        (dict(mcp_servers={}), "orch"),
        (dict(tools=None), "tool names"),
        (dict(prompt="hi"), "stream-json"),
        (dict(json_schema='{"type":"object"}'), "stream-json"),
    ],
)
def test_commander_refuses(kw, match):
    with pytest.raises(ValueError, match=match):
        build(Role.COMMANDER, **kw)


def test_worker_env_has_no_commander_keys():
    env = build(Role.R1).env
    assert not (set(cl.COMMANDER_ENV) - set(cl.INSTRUCTIONS_OFF_ENV)) & set(env)


@pytest.mark.parametrize("role", [Role.R0, Role.R1])
def test_every_role_turns_off_instruction_files(role):
    """DN-06 (a): workers and judges never read CLAUDE.md or auto memory (as the commander)."""
    env = dict(build(role).env)
    assert {k: env.get(k) for k in cl.INSTRUCTIONS_OFF_ENV} == dict(cl.INSTRUCTIONS_OFF_ENV)
    assert set(cl.INSTRUCTIONS_OFF_ENV) <= set(cl.COMMANDER_ENV)


# --------------------------------------------------------------------------- build_launch: errors


@pytest.mark.parametrize(
    "kw, match",
    [
        (dict(model=""), "model"),
        (dict(model="  "), "model"),
        (dict(credential=Credential(kind="agy_os_login")), "not usable"),
        (dict(credential=Credential(kind="claude_oauth_token")), "no value"),
        (dict(effort="turbo"), "effort"),
        (dict(prompt=None), "prompt"),
        (dict(stream_input=True), "exclusive"),
    ],
)
def test_build_refuses(kw, match):
    with pytest.raises(ValueError, match=match):
        build(Role.R1, **kw)


def test_api_key_credential():
    launch = build(Role.R1, credential=Credential(kind="anthropic_api_key", value=TOKEN))
    env = dict(launch.env)
    assert env["ANTHROPIC_API_KEY"] == TOKEN
    assert "CLAUDE_CODE_OAUTH_TOKEN" not in env
    assert launch.expected_auth_sources == frozenset({"ANTHROPIC_API_KEY"})
    assert adapter().precheck(launch) == []


def test_manager_env_does_not_leak():
    launch = build(Role.R1)
    env = dict(launch.env)
    assert MANAGER_KEY not in env.values()
    assert "SSH_AUTH_SOCK" not in env
    assert "CLAUDE_CODE_USE_BEDROCK" not in env
    assert env["HOME"] == str(HOME)


@pytest.mark.parametrize("role", list(Role))
def test_credential_value_never_in_repr_argv_or_files(role):
    s = spec(role)
    launch = adapter().build_launch(s)
    assert TOKEN not in repr(s)
    assert TOKEN not in repr(s.credential)
    assert TOKEN not in repr(launch)
    assert MANAGER_KEY not in repr(s)
    assert all(TOKEN not in tok for tok in launch.argv)
    assert all(TOKEN not in text for text in launch.files.values())
    assert launch.env["CLAUDE_CODE_OAUTH_TOKEN"] == TOKEN  # it is only in env


# --------------------------------------------------------------------------- precheck


@pytest.mark.parametrize("role", list(Role))
def test_precheck_clean(role):
    assert adapter().precheck(build(role)) == []


def _argv_edit(launch: Launch, *, add: tuple[str, ...] = (), drop: tuple[str, ...] = ()) -> Launch:
    argv = [t for t in launch.argv if t not in drop]
    if "--" in argv:
        i = argv.index("--")
        argv[i:i] = list(add)
    else:
        argv += list(add)
    return dataclasses.replace(launch, argv=tuple(argv))


@pytest.mark.parametrize(
    "add, drop, expected",
    [
        (("--bare",), (), [pc.FLAG_BARE]),
        (("--resume", "abc"), (), [pc.FLAG_RESUME]),
        (("--continue",), (), [pc.FLAG_RESUME]),
        (("--fork-session",), (), [pc.FLAG_RESUME]),
        (("--dangerously-skip-permissions",), (), [pc.FLAG_BYPASS_PERMISSIONS]),
        # The flag also overrides R1's "default" from the settings file.
        (("--permission-mode", "bypassPermissions"), (), [pc.FLAG_BYPASS_PERMISSIONS, pc.ROLE_MODE_MISMATCH]),
        # "manual" is the flag's name for "default" (2.1.336/2.1.337 --help).
        (("--permission-mode", "manual"), (), []),
        (("--permission-mode", "acceptEdits"), (), [pc.ROLE_MODE_MISMATCH]),
        ((), ("-p",), [pc.FLAG_PRINT_MISSING]),
        ((), ("--strict-mcp-config",), [pc.FLAG_STRICT_MCP_MISSING]),
    ],
)
def test_precheck_argv(add, drop, expected):
    launch = _argv_edit(build(Role.R1), add=add, drop=drop)
    assert codes(adapter().precheck(launch)) == expected


@pytest.mark.parametrize("role", list(Role))
def test_every_role_expects_the_mode_the_scrub_starts(role):
    """The scrub stays on and claude starts every role in "default" (paid P0, 2.1.337):
    the init check expects exactly that, and any other mode is drift."""
    launch = build(role)
    assert launch.env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"] == "1"
    assert cl.PERMISSION_MODE[role] == "default"
    assert settings_of(launch)["permissions"]["defaultMode"] == "default"
    assert "--permission-mode" not in launch.argv
    init = Init(
        harness="claude",
        raw={},
        permission_mode="default",
        tools=tuple(sorted(launch.expected_tools)),
        cwd=str(launch.cwd),
        cli_version="2.1.337",
        auth_source="none",
        mcp_servers=tuple(McpServer(name=n, status="connected") for n in launch.expected_mcp),
    )
    assert adapter().check_init(init, launch) == []
    for other in ("plan", "acceptEdits", "dontAsk", "bypassPermissions", "auto", None):
        drift = dataclasses.replace(init, permission_mode=other)
        assert pc.PERMISSION_MODE_MISMATCH in codes(adapter().check_init(drift, launch)), other


def test_r1_edit_rules_cover_the_resolved_workdir(tmp_path):
    real = tmp_path / "real-work"
    real.mkdir()
    link = tmp_path / "work-link"
    link.symlink_to(real)
    rules = cl.workdir_edit_rules(link)
    assert rules == [f"Edit(/{link}/**)", f"Edit(/{real.resolve()}/**)"]
    assert cl.workdir_edit_rules(real.resolve()) == [f"Edit(/{real.resolve()}/**)"]
    launch = build(Role.R1, workdir=link)
    assert settings_of(launch)["permissions"]["allow"] == ["Bash", *rules]
    assert adapter().precheck(launch) == []


@pytest.mark.parametrize(
    "role, allow",
    [
        (Role.R0, ["Read"]),
        (Role.R0, ["Bash"]),
        (Role.R1, ["Bash", "Edit"]),  # edits anywhere: blockWritesOutside... is the only fence
        (Role.R1, ["Bash", "Edit(//orch-test/**)"]),  # a parent of the workdir
        (Role.R1, ["Bash", f"Edit(/{WORK}/**)", "WebFetch"]),
        (Role.R1, ["Bash(*)", f"Edit(/{WORK}/**)"]),
        (Role.R1, "Bash"),  # not a list
        (Role.COMMANDER, [*ORCH_TOOLS, "Bash"]),
        (Role.COMMANDER, [*ORCH_TOOLS, "mcp__github__create_issue"]),
        (Role.COMMANDER, [*ORCH_TOOLS, "mcp__orch"]),
    ],
)
def test_precheck_refuses_allow_rules_beyond_the_role(role, allow):
    """In "default" the allow rules are the lock (cl.PERMISSION_MODE)."""
    launch = _set_settings(build(role), allow=allow)
    assert codes(adapter().precheck(launch)) == [pc.ROLE_ALLOW_RULE]


@pytest.mark.parametrize(
    "role, allow",
    [
        (Role.R0, []),
        (Role.R1, ["Bash"]),
        (Role.R1, [f"Edit(/{WORK}/**)"]),
        (Role.COMMANDER, list(ORCH_TOOLS[:1])),
    ],
)
def test_precheck_accepts_fewer_allow_rules(role, allow):
    """Fewer rules only deny more; that fails closed."""
    assert adapter().precheck(_set_settings(build(role), allow=allow)) == []


@pytest.mark.parametrize("role", list(Role))
@pytest.mark.parametrize(
    "add",
    [
        ("--allowedTools", "WebFetch,Bash(curl:*)"),
        ("--allowed-tools", "Edit"),
        ("--allowedTools=Read",),
        ("--add-dir", "/"),
        ("--add-dir=/",),
    ],
)
def test_precheck_refuses_argv_flags_that_widen_the_allow_rules(role, add):
    """Every role starts in "default", so the settings file's allow rules are the lock;
    argv flags that add rules or directories would pass the settings comparison."""
    launch = _argv_edit(build(role), add=add)
    assert codes(adapter().precheck(launch)) == [pc.FORBIDDEN_FLAG]


def test_precheck_ignores_prompt_text_after_terminator():
    launch = build(Role.R1, prompt="--bare --resume x --dangerously-skip-permissions")
    assert adapter().precheck(launch) == []


def test_precheck_missing_settings_and_unmanaged_files():
    launch = build(Role.R1)
    argv = list(launch.argv)
    i = argv.index("--settings")
    no_settings = dataclasses.replace(launch, argv=tuple(argv[:i] + argv[i + 2 :]))
    assert codes(adapter().precheck(no_settings)) == ["flag_missing"]

    argv[i + 1] = "/orch-test/elsewhere/settings.json"
    unmanaged = dataclasses.replace(launch, argv=tuple(argv))
    assert codes(adapter().precheck(unmanaged)) == ["file_not_managed"]


def test_precheck_files():
    launch = build(Role.R1)
    inside = dataclasses.replace(launch, files={**launch.files, WORK / ".claude" / "settings.json": "{}"})
    assert codes(adapter().precheck(inside)) == ["file_inside_workdir"]
    for text, code in [("not json", "settings_invalid"), ("[]", "settings_invalid")]:
        broken = dataclasses.replace(launch, files={**launch.files, SETTINGS: text})
        assert codes(adapter().precheck(broken)) == [code]
    no_sandbox = json.loads(launch.files[SETTINGS])
    del no_sandbox["sandbox"]
    weak = dataclasses.replace(launch, files={**launch.files, SETTINGS: json.dumps(no_sandbox)})
    assert codes(adapter().precheck(weak)) == ["sandbox_not_enforced"]


def _env_edit(launch: Launch, *, set_: dict | None = None, drop: tuple[str, ...] = ()) -> Launch:
    env = {k: v for k, v in launch.env.items() if k not in drop}
    env.update(set_ or {})
    return dataclasses.replace(launch, env=env)


@pytest.mark.parametrize(
    "set_, drop, expected",
    [
        ({"ANTHROPIC_API_KEY": "sk-test-not-real"}, (), ["multiple_credentials", "env_forbidden_key"]),
        ({}, ("CLAUDE_CODE_OAUTH_TOKEN",), ["no_credential"]),
        ({"ANTHROPIC_BASE_URL": "https://gateway.invalid"}, (), ["env_forbidden_key"]),
        ({"CLAUDE_CODE_USE_SOMETHING_NEW": "1"}, (), ["env_forbidden_key"]),
        ({"CLAUDE_CODE_SIMPLE": "1"}, (), ["env_forbidden_key"]),
        ({"CLAUDE_CODE_RETRY_WATCHDOG": "1"}, (), ["env_retry_watchdog"]),
        ({"CLAUDE_CODE_SUBPROCESS_ENV_SCRUB": "0"}, (), ["env_scrub_off"]),
        ({}, ("CLAUDE_CODE_DISABLE_CLAUDE_MDS",), ["env_instructions_on"]),
        ({"CLAUDE_CODE_DISABLE_AUTO_MEMORY": "0"}, (), ["env_instructions_on"]),
        ({}, ("DISABLE_AUTOUPDATER",), ["autoupdater_enabled"]),
        ({}, ("CLAUDE_CONFIG_DIR",), ["config_dir_missing"]),
        ({"CLAUDE_CONFIG_DIR": str(WORK / ".claude")}, (), ["config_dir_inside_workdir"]),
    ],
)
def test_precheck_env(set_, drop, expected):
    launch = _env_edit(build(Role.R1), set_=set_, drop=drop)
    problems = adapter().precheck(launch)
    assert codes(problems) == expected
    text = repr(problems)
    assert TOKEN not in text and "sk-test-not-real" not in text and "gateway.invalid" not in text


def test_precheck_api_route_allows_its_key_only():
    launch = build(Role.R1, credential=Credential(kind="anthropic_api_key", value=TOKEN))
    gateway = _env_edit(launch, set_={"ANTHROPIC_BASE_URL": "https://gateway.invalid"})
    assert codes(adapter().precheck(gateway)) == ["env_forbidden_key"]


# --------------------------------------------------------------------------- parsing fixtures


ALL_FIXTURES = sorted(p.name for p in FIX.glob("synthetic_*.jsonl"))


def test_fixture_set_is_complete():
    assert len(ALL_FIXTURES) == 14


@pytest.mark.parametrize("name", ALL_FIXTURES)
def test_every_fixture_line_parses(name):
    a = adapter()
    for line in lines(name):
        json.loads(line)
        events = a.parse_stdout_line(line)
        assert events, line
        assert all(e.harness == "claude" for e in events)
    text = (FIX / name).read_text()
    assert TOKEN not in text and "sk-" not in text


def test_r1_normal():
    events = parse_file("synthetic_r1_normal.jsonl")
    assert [type(e) for e in events] == [
        Init,
        RateLimit,
        Text,
        ToolUse,
        ToolResult,
        ToolUse,
        ToolResult,
        Text,
        Result,
    ]
    init = events[0]
    assert init.cli_version == "2.1.336"
    assert init.model == MODEL
    assert init.permission_mode == "default"
    assert init.tools == cl.R1_TOOLS
    assert init.auth_source == "none"
    assert init.cwd == str(WORK)
    assert init.session_id == "00000000-0000-4000-8000-00000000c1a0"
    assert events[1].status is RateStatus.ALLOWED and events[1].resets_at == 1796511600.0
    assert [e.name for e in events if isinstance(e, ToolUse)] == ["Bash", "Edit"]
    assert events[3].input == {"command": "pytest -q"} and events[3].id == "toolu_01"
    assert [e.tool_use_id for e in events if isinstance(e, ToolResult)] == ["toolu_01", "toolu_02"]
    res = events[-1]
    assert res.is_error is False and res.subtype == "success" and res.num_turns == 3
    assert res.served_models == ("claude-opus-5-5", "claude-haiku-5-5")
    assert res.usage == Usage(
        input_tokens=1500, output_tokens=380, cache_read_tokens=18000, cache_write_tokens=2400
    )
    assert res.cost_usd == pytest.approx(0.412)
    assert res.denials == ()
    assert res.text == "Fixed the sign in add()."
    assert adapter().check_init(init, build(Role.R1)) == []


def test_rate_limit_rejected():
    events = parse_file("synthetic_rate_limit_rejected.jsonl")
    rl = next(e for e in events if isinstance(e, RateLimit))
    assert rl.status is RateStatus.REJECTED
    assert rl.window == "five_hour"
    assert rl.resets_at == 1796511600.0
    assert rl.utilization == 1.0
    err = next(e for e in events if isinstance(e, Error))
    assert err.kind is ErrorKind.QUOTA and err.source == "stream"
    assert "session limit" in err.message
    assert events[-1].is_error is True and events[-1].served_models == ()


def test_rate_limit_warning_overage():
    events = parse_file("synthetic_rate_limit_warning_overage.jsonl")
    rl = next(e for e in events if isinstance(e, RateLimit))
    assert rl.status is RateStatus.WARNING
    assert rl.utilization == pytest.approx(0.85)
    assert rl.overage_enabled is True and rl.using_overage is False
    assert rl.window == "seven_day"
    assert not any(isinstance(e, Error) for e in events)
    assert events[-1].is_error is False


def test_api_retry_529_then_success():
    events = parse_file("synthetic_api_retry_529.jsonl")
    retries = [e for e in events if isinstance(e, ApiRetry)]
    assert [(r.attempt, r.max_retries, r.delay_ms, r.http_status) for r in retries] == [
        (1, 10, 1200, 529),
        (2, 10, 2400, 529),
    ]
    assert all(r.error_kind is ErrorKind.OVERLOADED for r in retries)
    assert events[-1].is_error is False and events[-1].served_models == ("claude-opus-5-5",)


def test_billing_error():
    events = parse_file("synthetic_billing_error.jsonl")
    errors = [e for e in events if isinstance(e, Error)]
    assert [e.kind for e in errors] == [ErrorKind.BILLING]
    assert errors[0].message == "Credit balance is too low"
    assert events[-1].is_error is True


def test_credits_required():
    events = parse_file("synthetic_credits_required.jsonl")
    rl = next(e for e in events if isinstance(e, RateLimit))
    assert rl.status is RateStatus.REJECTED and rl.resets_at == 1796900000.0
    kinds = [e.kind for e in events if isinstance(e, Error)]
    assert kinds == [ErrorKind.CREDITS_REQUIRED, ErrorKind.QUOTA]


def test_auth_failed():
    events = parse_file("synthetic_auth_failed.jsonl")
    errors = [e for e in events if isinstance(e, Error)]
    assert [e.kind for e in errors] == [ErrorKind.AUTH]
    assert "OAuth token revoked" in errors[0].message
    assert events[-1].is_error is True and "Please run /login" in events[-1].text


def test_wrong_auth_path():
    init = first_init("synthetic_wrong_auth_path.jsonl")
    assert init.auth_source == "ANTHROPIC_API_KEY"
    problems = adapter().check_init(init, build(Role.R1))
    assert codes(problems) == ["auth_source_mismatch"]
    # The same init is right for an API-route launch.
    api = build(Role.R1, credential=Credential(kind="anthropic_api_key", value=TOKEN))
    assert adapter().check_init(init, api) == []


def test_disallowed_mcp():
    init = first_init("synthetic_disallowed_mcp.jsonl")
    assert init.mcp_servers == (McpServer(name="github", status="connected"),)
    problems = adapter().check_init(init, build(Role.R1))
    assert codes(problems) == ["tools_mismatch", "mcp_not_allowed"]
    assert "mcp__github__create_issue" in problems[0].detail
    assert problems[1].detail == "github"


def test_commander_init_ok():
    events = parse_file("synthetic_commander_init_ok.jsonl")
    init = events[0]
    assert isinstance(init, Init)
    assert adapter().check_init(init, build(Role.COMMANDER)) == []
    replay = events[1]
    assert isinstance(replay, Unknown) and replay.raw["isReplay"] is True
    assert [e.name for e in events if isinstance(e, ToolUse)] == ["mcp__orch__status"]
    assert events[-1].raw["user_message_uuid"] == replay.raw["uuid"]


def test_commander_init_with_bash():
    init = first_init("synthetic_commander_init_bash.jsonl")
    problems = adapter().check_init(init, build(Role.COMMANDER))
    assert codes(problems) == ["tools_mismatch", "commander_forbidden_tool"]
    assert problems[1].detail == "Bash"


def test_compaction():
    events = parse_file("synthetic_compaction.jsonl")
    comp = [e for e in events if isinstance(e, Compaction)]
    assert len(comp) == 1 and comp[0].trigger == "auto" and comp[0].pre_tokens == 100512


def test_r0_structured():
    events = parse_file("synthetic_r0_structured.jsonl")
    init = events[0]
    with_schema = build(
        Role.R0, json_schema='{"type":"object"}', workdir=Path("/orch-test/attempt-2/snapshot")
    )
    assert adapter().check_init(init, with_schema) == []
    without = build(Role.R0, workdir=Path("/orch-test/attempt-2/snapshot"))
    assert codes(adapter().check_init(init, without)) == ["tools_mismatch"]
    assert events[-1].structured == {"verdict": "pass", "notes": []}


@pytest.mark.parametrize(
    "value, state",
    [(True, "enabled"), (False, "disabled"), ("unknown", None), (None, None), (1, None), ("true", None)],
)
def test_init_sandbox_enabled(value, state):
    """Internal init field of 2.1.336/2.1.337; only a real bool counts."""
    obj = {"type": "system", "subtype": "init", "session_id": "s", "permissionMode": "default"}
    if value is not None:
        obj["sandbox_enabled"] = value
    (init,) = adapter().parse_stdout_line(json.dumps(obj))
    assert init.sandbox == state


def test_startup_sandbox_unavailable():
    events = parse_file("synthetic_startup_sandbox_unavailable.jsonl")
    assert [type(e) for e in events] == [Error, Result]
    err, res = events
    # The CLI refused our launch: harness drift, not a task or vendor error (§5).
    assert err.kind is ErrorKind.HARNESS and err.source == "stream"
    assert "sandbox_required_unavailable" in err.message
    assert res.is_error is True and res.subtype == "error_during_execution"
    assert "sandbox" in res.text
    assert res.raw["startup_failure_reason"] == "sandbox_required_unavailable"
    assert res.served_models == () and res.usage == Usage()


# --------------------------------------------------------------------------- parsing edge cases


@pytest.mark.parametrize("line", ["", "   ", "\n"])
def test_blank_lines(line):
    assert adapter().parse_stdout_line(line) == []


@pytest.mark.parametrize(
    "line",
    [
        "not json",
        "{broken",
        "[1, 2]",
        '"text"',
        "42",
        '{"type": "mystery"}',
        '{"no_type": true}',
        '{"type": "system", "subtype": "informational", "tag": "other_notice", "content": "x"}',
        '{"type": "system", "subtype": "informational", "content": "plain notice"}',
        '{"type": "system", "subtype": "permission_denied"}',
        '{"type": "user", "message": {"role": "user", "content": "plain"}}',
        "[" * 100000,
    ],
)
def test_unknown_lines_never_raise(line):
    events = adapter().parse_stdout_line(line)
    assert len(events) == 1 and isinstance(events[0], Unknown)


def test_settings_not_in_effect_is_a_harness_error():
    """A skipped --settings file means the role's locks are not in effect (§1.3, §5, §7.2)."""
    line = json.dumps(
        {
            "type": "system",
            "subtype": "informational",
            "level": "warning",
            "tag": "settings_not_in_effect",
            "content": "Settings from --settings were skipped: invalid value",
            "uuid": "00000000-0000-4000-8000-000000000099",
            "session_id": "s",
        }
    )
    (ev,) = adapter().parse_stdout_line(line)
    assert isinstance(ev, Error) and ev.kind is ErrorKind.HARNESS and ev.source == "stream"
    assert ev.message.startswith("settings_not_in_effect: Settings from --settings were skipped")
    (bare,) = adapter().parse_stdout_line(
        '{"type": "system", "subtype": "informational", "tag": "settings_not_in_effect"}'
    )
    assert bare.kind is ErrorKind.HARNESS and bare.message == "settings_not_in_effect"


def test_harness_errors_classify_as_drift():
    """End to end: a clean run whose settings were skipped is harness_drift, not success (§5)."""
    events = parse_file("synthetic_r1_normal.jsonl")
    facts = RunFacts(harness="claude", exit_code=0)
    assert classify(events, facts, now=0.0).outcome is Outcome.SUCCEEDED
    notice = '{"type": "system", "subtype": "informational", "tag": "settings_not_in_effect", "content": "x"}'
    skipped = [*events[:1], *adapter().parse_stdout_line(notice), *events[1:]]
    assert classify(skipped, facts, now=0.0).outcome is Outcome.HARNESS_DRIFT
    failed = RunFacts(harness="claude", exit_code=1)
    startup = parse_file("synthetic_startup_sandbox_unavailable.jsonl")
    assert classify(startup, failed, now=0.0).outcome is Outcome.HARNESS_DRIFT
    (flag,) = adapter().parse_stderr("error: unknown option '--x'\n")
    # With an init event too: the rejected flag is the reason, not a missing event.
    with_init = [first_init("synthetic_r1_normal.jsonl"), flag]
    assert classify(with_init, failed, now=0.0).outcome is Outcome.HARNESS_DRIFT


def test_result_without_startup_failure_has_no_harness_error():
    (res,) = adapter().parse_stdout_line('{"type": "result", "subtype": "success", "is_error": false}')
    assert isinstance(res, Result)
    (res,) = adapter().parse_stdout_line('{"type": "result", "startup_failure_reason": ""}')
    assert isinstance(res, Result)


def test_odd_shapes_do_not_raise():
    a = adapter()
    assert a.parse_stdout_line('{"type": "assistant", "message": null}') == []
    res = a.parse_stdout_line('{"type": "result"}')[0]
    assert isinstance(res, Result) and res.is_error is True and res.usage is None
    rl = a.parse_stdout_line('{"type": "rate_limit_event", "rate_limit_info": {"status": "weird"}}')[0]
    assert rl.status is RateStatus.UNKNOWN
    rl = a.parse_stdout_line('{"type": "rate_limit_event"}')[0]
    assert rl.status is RateStatus.UNKNOWN and rl.resets_at is None
    init = a.parse_stdout_line('{"type": "system", "subtype": "init", "tools": "Bash", "mcp_servers": [1]}')[
        0
    ]
    assert isinstance(init, Init) and init.tools == () and init.mcp_servers == ()
    ev = a.parse_stdout_line('{"type": "assistant", "message": {"content": "plain string"}}')
    assert [type(e) for e in ev] == [Text]
    ev = a.parse_stdout_line('{"type": "assistant", "message": {"content": [{"type": "image"}]}}')
    assert [type(e) for e in ev] == [Unknown]


def test_api_retry_kinds():
    a = adapter()

    def kind(**fields) -> ErrorKind:
        obj = {"type": "system", "subtype": "api_retry", "attempt": 1, **fields}
        (ev,) = a.parse_stdout_line(json.dumps(obj))
        assert isinstance(ev, ApiRetry)
        return ev.error_kind

    assert kind(error="rate_limit", error_status=429) is ErrorKind.RATE_LIMIT
    assert kind(error="unknown", error_status=429) is ErrorKind.RATE_LIMIT
    assert kind(error="unknown", error_status=503) is ErrorKind.SERVER
    assert kind(error="unknown", error_status=529) is ErrorKind.OVERLOADED
    assert kind(error="server_error", error_status=500) is ErrorKind.SERVER
    assert kind(error="unknown", error_status=None, no_response={"waited_ms": 180000}) is ErrorKind.NETWORK
    assert kind(error="authentication_failed", error_status=401) is ErrorKind.AUTH
    assert kind(error="something_new") is ErrorKind.UNKNOWN


@pytest.mark.parametrize(
    "error, text, expected",
    [
        # errors.md "You've hit your monthly spend limit"
        (
            "rate_limit",
            "You've hit your monthly spend limit · raise it at https://claude.ai/settings/usage",
            "billing",
        ),
        ("rate_limit", "You've hit your team's shared budget · ask your admin to raise it", "billing"),
        ("rate_limit", "You've hit your individual usage limit", "billing"),
        # errors.md "You've hit your session limit"
        ("rate_limit", "You’ve hit your Opus limit · resets 3:45pm", "quota"),
        ("unknown", "You've hit your weekly limit · resets Mon 12:00am", "quota"),
        # errors.md "Request rejected (429)": a 429 with no plan text stays rate_limit
        (
            "rate_limit",
            "API Error: Request rejected (429) · this may be a temporary capacity issue.",
            "rate_limit",
        ),
        (
            "billing_error",
            "Credit balance too low · Add funds: https://platform.claude.com/settings/billing",
            "billing",
        ),
        ("server_error", "API Error: Repeated 529 Overloaded errors.", "server"),
        ("model_not_found", "There's an issue with the selected model (claude-x).", "model_not_found"),
        ("oauth_org_not_allowed", "", "auth"),
        ("account_on_hold", "", "auth"),
        ("invalid_request", "", "invalid_request"),
        ("max_output_tokens", "", "unknown"),
    ],
)
def test_assistant_error_kinds(error, text, expected):
    obj = {
        "type": "assistant",
        "error": error,
        "message": {"role": "assistant", "content": [{"type": "text", "text": text}] if text else []},
    }
    (ev,) = adapter().parse_stdout_line(json.dumps(obj, ensure_ascii=False))
    assert isinstance(ev, Error) and ev.source == "stream"
    assert ev.kind == ErrorKind(expected)
    assert ev.message == (text or error)


def test_refusals():
    a = adapter()
    (ev,) = a.parse_stdout_line(
        '{"type": "system", "subtype": "model_refusal_no_fallback", "original_model": "claude-opus-5-5"}'
    )
    assert isinstance(ev, Error) and ev.kind is ErrorKind.CONTENT_BLOCKED and "claude-opus-5-5" in ev.message
    obj = {
        "type": "assistant",
        "message": {"content": [{"type": "text", "text": "No."}], "stop_reason": "refusal"},
    }
    events = a.parse_stdout_line(json.dumps(obj))
    assert [type(e) for e in events] == [Text, Error]
    assert events[1].kind is ErrorKind.CONTENT_BLOCKED


@pytest.mark.parametrize(
    "value, expected",
    [
        (1796511600, 1796511600.0),
        (1796511600000, 1796511600.0),  # milliseconds
        (1796511600.5, 1796511600.5),
        ("2026-12-05T06:45:00Z", 1796453100.0),
        ("2026-12-05T15:45:00+09:00", 1796453100.0),
        ("soon", None),
        (0, None),
        (-5, None),
        (True, None),
        (None, None),
    ],
)
def test_resets_at_normalized(value, expected):
    obj = {"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": value}}
    (ev,) = adapter().parse_stdout_line(json.dumps(obj))
    assert ev.resets_at == expected


@pytest.mark.parametrize(
    "value, expected",
    [(0.5, 0.5), (1, 1.0), (85, 0.85), (100, 1.0), (-1, None), ("90", None), (False, None)],
)
def test_utilization_normalized(value, expected):
    obj = {"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning", "utilization": value}}
    (ev,) = adapter().parse_stdout_line(json.dumps(obj))
    assert ev.utilization == (pytest.approx(expected) if expected is not None else None)


def test_result_falls_back_to_api_usage_and_errors():
    obj = {
        "type": "result",
        "subtype": "error_max_turns",
        "is_error": True,
        "num_turns": 9,
        "usage": {"input_tokens": 7, "output_tokens": 3, "cache_read_input_tokens": 2},
        "modelUsage": {},
        "errors": ["first", "second", 5],
        "permission_denials": [{"tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "rm"}}],
    }
    (res,) = adapter().parse_stdout_line(json.dumps(obj))
    assert res.usage == Usage(input_tokens=7, output_tokens=3, cache_read_tokens=2)
    assert res.text == "first; second"
    assert res.denials[0]["tool_name"] == "Bash"
    assert res.subtype == "error_max_turns"


# --------------------------------------------------------------------------- stderr


@pytest.mark.parametrize(
    "line, kind, status",
    [
        # errors.md "Authentication errors"
        ("Not logged in · Please run /login", "auth", None),
        ("Failed to authenticate: OAuth token revoked", "auth", None),
        ("Invalid API key · Fix external API key", "auth", None),
        ("Authentication required · Sign in again to continue", "auth", None),
        ("Could not resolve authentication method. Expected one of apiKey, authToken", "auth", None),
        # errors.md "Usage limits"
        ("Credit balance too low · Add funds: https://platform.claude.com/settings/billing", "billing", None),
        ("Credit balance is too low", "billing", None),
        (
            "You've hit your org's monthly spend limit · visit https://claude.ai/admin-settings/usage",
            "billing",
            None,
        ),
        ("You've hit your individual usage limit", "billing", None),
        ("spend limit reached · resets Dec 1", "billing", None),
        ("API Error: Usage credits required for 1M context · run /usage-credits", "billing", None),
        ("You've hit your session limit · resets 3:45pm", "quota", None),
        ("You've hit your Sonnet limit · resets 3:45pm", "quota", None),
        ("API Error: Server is temporarily limiting requests (not your usage limit)", "rate_limit", None),
        ("API Error: Request rejected (429) · this may be a temporary capacity issue.", "rate_limit", 429),
        # errors.md "Server errors"
        ("API Error: Repeated 529 Overloaded errors. The API is at capacity", "overloaded", 529),
        ("API Error: 500 Internal server error. This is a server-side issue", "server", 500),
        ("API Error: Server error mid-response. The response above may be incomplete.", "server", None),
        ("API Error: No response from API (waited 3m, then 10m on the retry).", "network", None),
        ("API Error: Connection lost mid-response. The response above may be incomplete.", "network", None),
        ("Request timed out", "network", None),
        # errors.md "Request errors"
        (
            "Model \"Sonnet5\" is not a recognized model id. Did you mean 'claude-sonnet-5'?",
            "model_not_found",
            None,
        ),
        ("There's an issue with the selected model (claude-x). It may not exist", "model_not_found", None),
        ("claude-opus-5-5 can't help with this. Start a new session to continue", "content_blocked", None),
        # a vendor-forced update (§4.7, P0-CONFIRM wording)
        ("Claude Code 2.1.337 is no longer supported. Please update to continue.", "upgrade_required", None),
        ("Update required: run claude update", "upgrade_required", None),
        # the CLI rejected our argv (harness drift, §5)
        ("error: unknown option '--no-such-flag'", "harness", None),
        ("error: option '--model <model>' argument missing", "harness", None),
    ],
)
def test_parse_stderr_known_lines(line, kind, status):
    (ev,) = adapter().parse_stderr(line + "\n")
    assert isinstance(ev, Error)
    assert ev.kind == ErrorKind(kind)
    assert ev.http_status == status
    assert ev.source == "stderr"
    assert ev.message == line


def test_parse_stderr_other_lines_and_truncation():
    a = adapter()
    assert a.parse_stderr("") == []
    assert a.parse_stderr("warming up\nall good\n") == []
    two = a.parse_stderr("noise\nNot logged in · Please run /login\n\nRequest timed out\n")
    assert [e.kind for e in two] == [ErrorKind.AUTH, ErrorKind.NETWORK]
    (long,) = a.parse_stderr("Request timed out " + "x" * 2000)
    assert len(long.message) == 500


# --------------------------------------------------------------------------- check_init


def _init(**kw) -> Init:
    base: dict = dict(
        harness="claude",
        session_id="s",
        cli_version="2.1.336",
        model=MODEL,
        permission_mode="default",
        tools=cl.R1_TOOLS,
        mcp_servers=(),
        auth_source="none",
        cwd=str(WORK),
    )
    base.update(kw)
    return Init(**base)


@pytest.mark.parametrize(
    "kw, expected",
    [
        ({}, []),
        ({"auth_source": "oauth"}, []),
        ({"auth_source": "apiKeyHelper"}, ["auth_source_mismatch"]),
        ({"auth_source": None}, ["auth_source_mismatch"]),
        ({"permission_mode": "acceptEdits"}, ["permission_mode_mismatch"]),
        ({"permission_mode": None}, ["permission_mode_mismatch"]),
        ({"sandbox": "enabled"}, []),
        ({"sandbox": "disabled"}, ["sandbox_unavailable"]),
        ({"cwd": "/orch-test/attempt-1/other"}, ["cwd_mismatch"]),
        ({"cwd": "/orch-test/attempt-1/work/"}, []),
        ({"cwd": None}, ["cwd_mismatch"]),
        ({"cli_version": "2.1.338"}, ["cli_version_untested"]),
        ({"cli_version": None}, ["cli_version_missing"]),
        ({"tools": ("Bash", "Read")}, ["tools_mismatch"]),
        ({"tools": (*cl.R1_TOOLS, "WebFetch")}, ["tools_mismatch"]),
        ({"tools": (*cl.R1_TOOLS, "StructuredOutput")}, ["tools_mismatch"]),
    ],
)
def test_check_init_r1(kw, expected):
    assert codes(adapter().check_init(_init(**kw), build(Role.R1))) == expected


def test_check_init_r0_mode_and_sandbox():
    launch = build(Role.R0)
    init = _init(tools=cl.R0_TOOLS)
    assert adapter().check_init(init, launch) == []
    assert codes(adapter().check_init(dataclasses.replace(init, permission_mode="plan"), launch)) == [
        "permission_mode_mismatch"
    ]
    # R0 runs no command: its settings file configures no sandbox, so init says false.
    assert adapter().check_init(dataclasses.replace(init, sandbox="disabled"), launch) == []


@pytest.mark.parametrize(
    "kw, expected",
    [
        ({}, []),
        ({"mcp_servers": (McpServer(name="orch", status="failed"),)}, ["mcp_not_connected"]),
        ({"mcp_servers": (McpServer(name="orch", status="pending"),)}, ["mcp_not_connected"]),
        ({"mcp_servers": ()}, ["mcp_not_connected"]),
        (
            {
                "mcp_servers": (
                    McpServer(name="orch", status="connected"),
                    McpServer(name="x", status="connected"),
                )
            },
            ["mcp_not_allowed"],
        ),
        ({"tools": (*ORCH_TOOLS, "mcp__x__y")}, ["tools_mismatch", "commander_forbidden_tool"]),
        ({"tools": (*ORCH_TOOLS, "Read")}, ["tools_mismatch", "commander_forbidden_tool"]),
        ({"tools": ORCH_TOOLS[:2]}, ["tools_mismatch"]),
        ({"permission_mode": "dontAsk"}, ["permission_mode_mismatch"]),
        ({"sandbox": "disabled"}, []),
    ],
)
def test_check_init_commander(kw, expected):
    base = dict(
        tools=ORCH_TOOLS,
        permission_mode="default",
        cwd=str(CMD_WORK),
        mcp_servers=(McpServer(name="orch", status="connected"),),
    )
    base.update(kw)
    assert codes(adapter().check_init(_init(**base), build(Role.COMMANDER))) == expected


def test_check_init_detects_ignored_settings_file():
    """-p ignores a settings file that fails validation (§1.3, §7.2). Under the scrub the
    mode cannot show it (every session starts in "default"); R1's sandbox, which only the
    file turns on, can: init sandbox_enabled false."""
    launch = build(Role.R1)
    assert codes(adapter().check_init(_init(sandbox="disabled"), launch)) == ["sandbox_unavailable"]
    # Any launch that runs Bash needs it, with or without a role.
    bash_r0 = dataclasses.replace(launch, role=None)
    assert codes(adapter().check_init(_init(sandbox="disabled"), bash_r0)) == ["sandbox_unavailable"]
    # An absent or "unknown" field proves nothing either way.
    assert adapter().check_init(_init(sandbox=None), launch) == []


@pytest.mark.parametrize("role", [Role.R1, Role.R0, Role.COMMANDER])
def test_launch_carries_the_versions_orch_followed(role):
    """Owner decision 3: an auto-promoted version (orch.cliver) reaches check_init via the launch."""
    followed = frozenset({"2.1.338"})
    assert build(role, allowed_cli_versions=followed).allowed_cli_versions == followed
    assert build(role).allowed_cli_versions == frozenset()


def test_check_init_accepts_a_version_orch_followed():
    launch = build(Role.R1, allowed_cli_versions=frozenset({"2.1.338"}))
    a = adapter()
    assert a.check_init(_init(cli_version="2.1.338"), launch) == []
    assert a.check_init(_init(cli_version="2.1.338 (Claude Code)"), launch) == []
    assert a.check_init(_init(cli_version="2.1.336"), launch) == []  # the tested range still holds
    assert codes(a.check_init(_init(cli_version="2.1.339"), launch)) == ["cli_version_untested"]
    assert codes(a.check_init(_init(cli_version=None), launch)) == ["cli_version_missing"]
    # Without the set (a hand-built launch, or the version was rolled back) it is refused.
    assert codes(a.check_init(_init(cli_version="2.1.338"), build(Role.R1))) == ["cli_version_untested"]
    # Every other drift check stays.
    drift = _init(cli_version="2.1.338", permission_mode="acceptEdits", cwd="/elsewhere")
    assert codes(a.check_init(drift, launch)) == ["permission_mode_mismatch", "cwd_mismatch"]


# --------------------------------------------------------------------------- role drives the checks


@pytest.mark.parametrize("role", list(Role))
def test_launch_carries_its_role(role):
    assert build(role).role is role


def _set_settings(launch: Launch, **perms) -> Launch:
    s = settings_of(launch)
    s["permissions"].update(perms)
    return dataclasses.replace(launch, files={**launch.files, SETTINGS: json.dumps(s)})


def _commander_init(**kw) -> Init:
    base = dict(
        tools=ORCH_TOOLS,
        permission_mode="default",
        cwd=str(CMD_WORK),
        mcp_servers=(McpServer(name="orch", status="connected"),),
    )
    base.update(kw)
    return _init(**base)


def test_check_init_commander_lock_follows_role_not_argv():
    launch = build(Role.COMMANDER)
    no_replay = _argv_edit(launch, drop=("--replay-user-messages",))
    bad = _commander_init(tools=(*ORCH_TOOLS, "Read"))
    # The commander lock holds without the argv marker the old inference used.
    assert codes(adapter().check_init(bad, no_replay)) == ["tools_mismatch", "commander_forbidden_tool"]
    # A worker launch never gets the commander lock, even with that marker in argv.
    worker = _argv_edit(build(Role.R1, prompt=None, stream_input=True), add=("--replay-user-messages",))
    assert worker.role is Role.R1
    assert adapter().check_init(_init(), worker) == []


def test_check_init_mode_comes_from_role():
    # Settings tampered to plan: init reports plan, but R1 must run in "default".
    launch = _set_settings(build(Role.R1), defaultMode="plan")
    assert codes(adapter().check_init(_init(permission_mode="plan"), launch)) == ["permission_mode_mismatch"]
    # R0 given --permission-mode acceptEdits: init agrees with argv, the role does not.
    r0 = _argv_edit(build(Role.R0), add=("--permission-mode", "acceptEdits"))
    init = _init(tools=cl.R0_TOOLS, permission_mode="acceptEdits")
    assert codes(adapter().check_init(init, r0)) == ["permission_mode_mismatch"]


def test_check_init_without_role_falls_back_to_argv():
    """A hand-built Launch (role None) keeps the old inference."""
    cmd = dataclasses.replace(build(Role.COMMANDER), role=None)
    bad = _commander_init(tools=(*ORCH_TOOLS, "Read"))
    assert codes(adapter().check_init(bad, cmd)) == ["tools_mismatch", "commander_forbidden_tool"]
    no_marker = _argv_edit(cmd, drop=("--replay-user-messages",))
    assert codes(adapter().check_init(bad, no_marker)) == ["tools_mismatch"]
    # Mode from the settings file, as before.
    r1 = dataclasses.replace(_set_settings(build(Role.R1), defaultMode="plan"), role=None)
    assert adapter().check_init(_init(permission_mode="plan"), r1) == []


def _replace_flag(launch: Launch, flag: str, value: str) -> Launch:
    argv = list(launch.argv)
    argv[argv.index(flag) + 1] = value
    return dataclasses.replace(launch, argv=tuple(argv))


@pytest.mark.parametrize(
    "role, edit, expected",
    [
        (Role.R0, lambda x: _argv_edit(x, drop=("--restricted",)), [pc.FLAG_RESTRICTED_MISSING]),
        (Role.COMMANDER, lambda x: _argv_edit(x, drop=("--restricted",)), [pc.FLAG_RESTRICTED_MISSING]),
        (
            Role.R0,
            lambda x: _replace_flag(x, "--tools", "Read,Write"),
            [pc.R0_TOOLS_NOT_READ_ONLY],
        ),
        (
            Role.R0,
            lambda x: _argv_edit(x, add=("--permission-mode", "plan")),
            [pc.ROLE_MODE_MISMATCH],
        ),
        (
            Role.COMMANDER,
            lambda x: _replace_flag(x, "--tools", "Read"),
            [pc.COMMANDER_BUILTIN_TOOLS],
        ),
        (
            Role.COMMANDER,
            lambda x: _set_settings(x, defaultMode="acceptEdits"),
            [pc.ROLE_MODE_MISMATCH],
        ),
        (Role.R1, lambda x: _set_settings(x, defaultMode="dontAsk"), [pc.ROLE_MODE_MISMATCH]),
        (Role.R1, lambda x: _set_settings(x, defaultMode="acceptEdits"), [pc.ROLE_MODE_MISMATCH]),
        (Role.R1, lambda x: _set_settings(x, allow=["Bash", "Edit"]), [pc.ROLE_ALLOW_RULE]),
        (Role.R0, lambda x: _set_settings(x, allow=["Read"]), [pc.ROLE_ALLOW_RULE]),
    ],
)
def test_precheck_role_locks(role, edit, expected):
    launch = edit(build(role))
    assert codes(adapter().precheck(launch)) == expected
    # Without a role the same launch passes these checks: the role is what drives them.
    assert codes(adapter().precheck(dataclasses.replace(launch, role=None))) == []


def test_precheck_r1_sandbox_required_by_role():
    """R1 runs sandboxed even when Bash is not listed (§7.2)."""
    launch = build(Role.R1, tools=("Read", "Edit"))
    s = settings_of(launch)
    del s["sandbox"]
    weak = dataclasses.replace(launch, files={**launch.files, SETTINGS: json.dumps(s)})
    assert codes(adapter().precheck(weak)) == [pc.SANDBOX_NOT_ENFORCED]
    # Fallback for a Launch without a role: only a listed Bash needs the sandbox, as before.
    assert codes(adapter().precheck(dataclasses.replace(weak, role=None))) == []


def test_precheck_relabelled_launch_is_refused():
    """A worker launch labelled as the commander fails the commander's locks."""
    launch = dataclasses.replace(build(Role.R1), role=Role.COMMANDER)
    assert codes(adapter().precheck(launch)) == [
        pc.ROLE_ALLOW_RULE,  # Bash and workdir edits are R1's rules; every role starts in "default"
        pc.FLAG_RESTRICTED_MISSING,
        pc.COMMANDER_BUILTIN_TOOLS,
    ]


# --------------------------------------------------------------------------- encode_user_message


def test_encode_user_message():
    a = adapter()
    line = a.encode_user_message("상태 알려줘\n두 번째 줄\r")
    # WorkerAdapter contract: one line, no trailing newline; send_line adds it.
    assert "\n" not in line and "\r" not in line and "상태" in line
    assert json.loads(line)["message"]["content"].endswith("\r")
    line = a.encode_user_message("상태 알려줘\n두 번째 줄")
    obj = json.loads(line)
    assert obj["type"] == "user"
    assert obj["message"] == {"role": "user", "content": "상태 알려줘\n두 번째 줄"}
    assert obj["parent_tool_use_id"] is None
    assert obj["client_composed"] is True
    assert uuid.UUID(obj["uuid"]).version == 4
    assert json.loads(a.encode_user_message("x"))["uuid"] != obj["uuid"]
    # The replayed copy of what we sent is an Unknown event, not an error.
    (ev,) = a.parse_stdout_line(json.dumps({**obj, "isReplay": True, "session_id": "s"}))
    assert isinstance(ev, Unknown)
