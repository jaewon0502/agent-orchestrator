"""Tests for the agy adapter (DESIGN §1.6, §1.9, §7.2, §16.8). No agy process is started."""

from __future__ import annotations

import dataclasses
import json
from datetime import UTC, datetime
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters.agy import (
    CAPABILITY,
    LOCKDOWN_DENY,
    MCP_CONFIG_REL,
    SETTINGS_REL,
    AgyAdapter,
    classify_agy_error,
    exit_code_events,
    parse_usage,
)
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
from orch.types import Error, ErrorKind, Init, McpServer, Result, Text, ToolResult, ToolUse, Unknown, Usage

FIX = Path(__file__).parent / "fixtures" / "agy"
LOGIN = Credential(kind="agy_os_login")
SOURCE_ENV = {
    "PATH": "/usr/bin:/bin",
    "LANG": "C.UTF-8",
    "HOME": "/Users/someone",
    "GEMINI_API_KEY": "not-a-real-key",
    "GOOGLE_API_KEY": "not-a-real-key",
    "SSH_AUTH_SOCK": "/tmp/agent.sock",
}


def make_spec(tmp_path: Path, role: Role = Role.R1, **kw) -> LaunchSpec:
    for d in ("work", "home", "state", "tmp"):
        (tmp_path / d).mkdir(exist_ok=True)
    base = dict(
        role=role,
        exe="/opt/agy/1.5.24/agy",
        workdir=tmp_path / "work",
        home=tmp_path / "home",
        state_dir=tmp_path / "state",
        tmpdir=tmp_path / "tmp",
        git_config_global=tmp_path / "state" / "gitconfig",
        model="gemini-3.1-pro",
        credential=LOGIN,
        prompt="Implement card C00123.",
        source_env=SOURCE_ENV,
    )
    if role is Role.COMMANDER:
        base.update(
            prompt=None, stream_input=True, mcp_servers={"orch": {"command": "/opt/orch/mcp", "args": []}}
        )
    base.update(kw)
    return LaunchSpec(**base)


def flag_value(argv: tuple[str, ...], flag: str) -> str:
    return argv[argv.index(flag) + 1]


def settings_of(launch: Launch) -> dict:
    return json.loads(launch.files[Path(flag_value(launch.argv, "--settings"))])


def lines(name: str) -> list[str]:
    return (FIX / name).read_text().splitlines()


def events_of(adapter: AgyAdapter, name: str) -> list:
    return [e for line in lines(name) for e in adapter.parse_stdout_line(line)]


def replace_argv(launch: Launch, argv: list[str]) -> Launch:
    return dataclasses.replace(launch, argv=tuple(argv))


def pcodes(problems) -> set[str]:
    """Problem codes as a set; every one must be an orch.problem_codes constant."""
    out = {p.code for p in problems}
    assert out <= pc.ALL, f"codes missing from orch.problem_codes: {out - pc.ALL}"
    return out


@pytest.fixture
def agy() -> AgyAdapter:
    return AgyAdapter()


# ------------------------------------------------------------- capability


def test_satisfies_protocol_and_capability(agy):
    adapter: WorkerAdapter = agy  # static check of the protocol
    for name in (
        "build_launch",
        "precheck",
        "parse_stdout_line",
        "parse_stderr",
        "check_init",
        "encode_user_message",
    ):
        assert callable(getattr(adapter, name))
    cap = CAPABILITY
    assert cap.harness == "agy" and AgyAdapter.harness == "agy"
    assert cap.auth_check_point == "prestart_only"
    assert cap.auth_concurrency == "per_home"
    assert cap.credential_delivery == "os_user_login"
    assert cap.serving_model_visible is False
    assert cap.limit_signals == ("agy usage", "AGY_ERROR", "exit 3")
    assert cap.halts_without_sandbox is False
    assert cap.tested_versions == "==1.5.24"
    assert dict(cap.autoupdate_env) == {"AGY_CLI_DISABLE_AUTO_UPDATE": "true"}
    assert cap.catalog_cmd == ("models",)


def test_recorded_help_has_required_flags():
    help_text = (FIX / "help_1.5.24.txt").read_text()
    assert set(CAPABILITY.required_flags) <= flags_from_help(help_text)
    assert version_in_range(parse_version(help_text.splitlines()[0]), CAPABILITY.tested_versions)
    assert not version_in_range(parse_version("1.5.25"), CAPABILITY.tested_versions)


# ------------------------------------------------------------- build_launch


def test_build_r1(agy, tmp_path):
    spec = make_spec(tmp_path, effort="high")
    launch = agy.build_launch(spec)
    argv = launch.argv
    assert argv[0] == spec.exe
    assert flag_value(argv, "-p") == "Implement card C00123."
    assert flag_value(argv, "--output-format") == "stream-json"
    assert flag_value(argv, "--mode") == "accept-edits"
    assert flag_value(argv, "--model") == "gemini-3.1-pro"
    assert flag_value(argv, "--effort") == "high"
    assert {"--sandbox", "--disable-slash-commands"} <= set(argv)
    assert flag_value(argv, "--log-file") == str(spec.state_dir / "agy.log")
    assert Path(flag_value(argv, "--settings")).parent == spec.state_dir
    for bad in (
        "--dangerously-skip-permissions",
        "--continue",
        "--resume",
        "--conversation",
        "--remote-agent",
    ):
        assert bad not in argv
    s = settings_of(launch)
    assert s["toolPermission"] == "proceed-in-sandbox"
    assert s["enableTerminalSandbox"] is True
    assert s["useG1Credits"] is False
    assert "modelProvider" not in s
    assert s["permissions"]["allow"] == []
    # empty HOME: same settings on disk, empty MCP list
    assert json.loads(launch.files[spec.home / SETTINGS_REL]) == s
    assert json.loads(launch.files[spec.home / MCP_CONFIG_REL]) == {"mcpServers": {}}
    assert launch.expected_mcp == frozenset()
    assert launch.stdin == "devnull"
    assert launch.cwd == spec.workdir
    assert spec.home / SETTINGS_REL in launch.watched_files
    assert spec.home / MCP_CONFIG_REL in launch.watched_files
    assert agy.precheck(launch) == []


def test_build_env_is_allowlisted(agy, tmp_path):
    spec = make_spec(tmp_path)
    env = agy.build_launch(spec).env
    assert env["HOME"] == str(spec.home)
    assert env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true"
    assert env["TMPDIR"] == str(spec.tmpdir)
    for key in ("GEMINI_API_KEY", "GOOGLE_API_KEY", "SSH_AUTH_SOCK"):
        assert key not in env


def test_build_r0_plan_with_schema(agy, tmp_path):
    spec = make_spec(tmp_path, role=Role.R0, json_schema='{"type":"object"}')
    launch = agy.build_launch(spec)
    assert flag_value(launch.argv, "--mode") == "plan"
    assert flag_value(launch.argv, "--json-schema") == '{"type":"object"}'
    assert "--sandbox" in launch.argv
    s = settings_of(launch)
    assert s["permissions"]["allow"] == []
    assert s["permissions"]["deny"][: len(LOCKDOWN_DENY)] == list(LOCKDOWN_DENY)
    assert "toolPermission" not in s
    assert agy.precheck(launch) == []


def test_build_commander(agy, tmp_path):
    spec = make_spec(tmp_path, role=Role.COMMANDER)
    launch = agy.build_launch(spec)
    argv = launch.argv
    assert "-p" not in argv
    assert flag_value(argv, "--input-format") == "stream-json"
    assert flag_value(argv, "--output-format") == "stream-json"
    assert flag_value(argv, "--mode") == "plan"
    assert "--sandbox" not in argv
    assert launch.stdin == "pipe"
    assert launch.expected_mcp == frozenset({"orch"})
    mcp = json.loads(launch.files[spec.home / MCP_CONFIG_REL])
    assert list(mcp["mcpServers"]) == ["orch"]
    s = settings_of(launch)
    assert s["permissions"]["allow"] == []
    assert set(LOCKDOWN_DENY) <= set(s["permissions"]["deny"])
    assert agy.precheck(launch) == []


@pytest.mark.parametrize(
    "kw",
    [
        dict(mcp_servers={}),
        dict(mcp_servers={"orch": {}, "github": {}}),
        dict(stream_input=False, prompt="hello"),
        dict(json_schema='{"type":"object"}'),
    ],
)
def test_build_commander_refuses(agy, tmp_path, kw):
    with pytest.raises(ValueError):
        agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER, **kw))


@pytest.mark.parametrize(
    "kw",
    [
        dict(credential=Credential(kind="gemini_api", value="k")),
        dict(credential=Credential(kind="claude_oauth_token", value="t")),
        dict(credential=Credential(kind="agy_os_login", value="unexpected")),
        dict(effort="turbo"),
        dict(model=""),
        dict(tools=("view_file",)),
        dict(prompt=None),
        dict(stream_input=True),  # both prompt and stream input
    ],
)
def test_build_refuses_bad_specs(agy, tmp_path, kw):
    with pytest.raises(ValueError):
        agy.build_launch(make_spec(tmp_path, **kw))


def test_home_mode_validation():
    with pytest.raises(ValueError):
        AgyAdapter(home_mode="shared")


def test_user_home_mode(tmp_path):
    user_home = tmp_path / "userhome"
    agy = AgyAdapter(home_mode="user", user_home=user_home)
    spec = make_spec(tmp_path)
    launch = agy.build_launch(spec)
    assert launch.env["HOME"] == str(user_home)
    # nothing is written into the user's HOME, only the session settings in state_dir
    assert list(launch.files) == [spec.state_dir / "agy-settings.json"]
    assert user_home / SETTINGS_REL in launch.watched_files
    assert user_home / MCP_CONFIG_REL in launch.watched_files
    assert agy.precheck(launch) == []
    with pytest.raises(ValueError):
        agy.build_launch(make_spec(tmp_path, mcp_servers={"docs": {"command": "x"}}))
    # the commander keeps its dedicated HOME
    cmd = agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER))
    assert cmd.env["HOME"] == str(spec.home)


def test_user_home_mode_from_source_env(tmp_path):
    launch = AgyAdapter(home_mode="user").build_launch(make_spec(tmp_path))
    assert launch.env["HOME"] == "/Users/someone"
    with pytest.raises(ValueError):
        AgyAdapter(home_mode="user").build_launch(make_spec(tmp_path, source_env={"PATH": "/bin"}))


def test_extra_settings_cannot_weaken_safety_keys(agy, tmp_path):
    extra = {
        "toolPermission": "always-proceed",
        "enableTerminalSandbox": False,
        "agentMode": "auto",
        "useG1Credits": True,
        "showThinking": True,
    }
    launch = agy.build_launch(make_spec(tmp_path, extra_settings=extra))
    s = settings_of(launch)
    assert s["toolPermission"] == "proceed-in-sandbox"
    assert s["enableTerminalSandbox"] is True
    assert s["useG1Credits"] is False
    assert "agentMode" not in s
    assert s["showThinking"] is True
    assert agy.precheck(launch) == []
    r0 = agy.build_launch(make_spec(tmp_path, role=Role.R0, extra_settings=extra))
    assert "toolPermission" not in settings_of(r0)


def test_google_ai_credits_need_both_policy_and_launch(tmp_path):
    """policy.toml [credits] arrives per launch; the adapter flag is the second gate (§19.2)."""
    spec = make_spec(tmp_path, allow_google_ai_credits=True)
    off = AgyAdapter()
    launch = off.build_launch(spec)
    assert settings_of(launch)["useG1Credits"] is True
    assert "allow_google_ai_credits" not in settings_of(launch)
    assert pcodes(off.precheck(launch)) == {pc.G1_CREDITS_ENABLED}
    on = AgyAdapter(allow_google_ai_credits=True)
    assert on.precheck(on.build_launch(spec)) == []
    # The adapter flag alone never turns credits on: the launch must ask too.
    plain = on.build_launch(make_spec(tmp_path))
    assert settings_of(plain)["useG1Credits"] is False
    assert on.precheck(plain) == []


def test_google_ai_credits_extra_settings_key_is_refused(tmp_path):
    with pytest.raises(ValueError, match="LaunchSpec.allow_google_ai_credits"):
        AgyAdapter(allow_google_ai_credits=True).build_launch(
            make_spec(tmp_path, extra_settings={"allow_google_ai_credits": True})
        )


# ------------------------------------------------------------- precheck


def codes(agy: AgyAdapter, launch: Launch) -> set[str]:
    return pcodes(agy.precheck(launch))


@pytest.mark.parametrize(
    "extra",
    [
        ["--dangerously-skip-permissions"],
        ["-dangerously-skip-permissions"],
        ["--continue"],
        ["-c"],
        ["--resume", "abc"],
        ["--conversation=abc"],
        ["--remote-agent"],
        ["--add-dir", "/"],
    ],
)
def test_precheck_forbidden_flags(agy, tmp_path, extra):
    launch = agy.build_launch(make_spec(tmp_path))
    assert "forbidden_flag" in codes(agy, replace_argv(launch, [*launch.argv, *extra]))


def drop_flag(argv: tuple[str, ...], flag: str, with_value: bool = True) -> list[str]:
    i = argv.index(flag)
    return [*argv[:i], *argv[i + (2 if with_value else 1) :]]


@pytest.mark.parametrize(
    ("flag", "with_value", "code"),
    [
        ("--mode", True, "missing_mode"),
        ("--model", True, "missing_model"),
        ("--sandbox", False, "sandbox_missing"),
        ("--settings", True, "flag_missing"),
        ("--log-file", True, "flag_missing"),
        ("--disable-slash-commands", False, "flag_missing"),
        ("--output-format", True, "output_format"),
        ("-p", True, "no_input"),
    ],
)
def test_precheck_missing_flags(agy, tmp_path, flag, with_value, code):
    launch = agy.build_launch(make_spec(tmp_path))
    assert code in codes(agy, replace_argv(launch, drop_flag(launch.argv, flag, with_value)))


def test_precheck_mode_auto_and_prompt_dash(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path))
    argv = list(launch.argv)
    argv[argv.index("--mode") + 1] = "auto"
    assert "mode_not_allowed" in codes(agy, replace_argv(launch, argv))
    dash = agy.build_launch(make_spec(tmp_path, prompt="--dangerously-skip-permissions"))
    assert "prompt_starts_with_dash" in codes(agy, dash)


@pytest.mark.parametrize(
    "key",
    [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_GEMINI_BASE_URL",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "AGY_ADC_AUTH",
    ],
)
def test_precheck_refuses_api_route_env(agy, tmp_path, key):
    launch = agy.build_launch(make_spec(tmp_path))
    bad = dataclasses.replace(launch, env={**launch.env, key: "x"})
    assert "env_forbidden_key" in codes(agy, bad)


def test_precheck_env_misc(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path))
    env = {k: v for k, v in launch.env.items() if k != "AGY_CLI_DISABLE_AUTO_UPDATE"}
    assert "autoupdater_enabled" in codes(agy, dataclasses.replace(launch, env=env))
    vendor = {**launch.env, "ANTIGRAVITY_LS_ADDRESS": "127.0.0.1:1"}
    assert "vendor_env" in codes(agy, dataclasses.replace(launch, env=vendor))


def rewrite_settings(launch: Launch, **changes) -> Launch:
    path = Path(flag_value(launch.argv, "--settings"))
    s = json.loads(launch.files[path])
    s.update(changes)
    return dataclasses.replace(launch, files={**launch.files, path: json.dumps(s)})


@pytest.mark.parametrize(
    ("changes", "code"),
    [
        ({"modelProvider": "gemini"}, "model_provider_set"),
        ({"useG1Credits": True}, "g1_credits_enabled"),
        ({"useG1Credits": None}, "g1_credits_not_explicit"),
        ({"toolPermission": "always-proceed"}, "tool_permission_always_proceed"),
        ({"toolPermission": "request-review"}, "tool_permission"),
        ({"enableTerminalSandbox": False}, "terminal_sandbox_off"),
        ({"permissions": {"allow": ["command(*)"], "deny": []}}, "permissions_allow_not_empty"),
    ],
)
def test_precheck_r1_settings(agy, tmp_path, changes, code):
    launch = agy.build_launch(make_spec(tmp_path))
    assert code in codes(agy, rewrite_settings(launch, **changes))


def test_precheck_plan_mode_needs_lockdown(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER))
    bad = rewrite_settings(launch, permissions={"allow": [], "deny": ["command(*)"]})
    assert "lockdown_deny_missing" in codes(agy, bad)


def test_precheck_disk_settings_and_mcp_files(agy, tmp_path):
    spec = make_spec(tmp_path, role=Role.COMMANDER)
    launch = agy.build_launch(spec)
    files = dict(launch.files)
    files[spec.home / SETTINGS_REL] = json.dumps({"modelProvider": "gemini", "useG1Credits": False})
    assert "model_provider_set" in codes(agy, dataclasses.replace(launch, files=files))
    files = dict(launch.files)
    files[spec.home / MCP_CONFIG_REL] = json.dumps({"mcpServers": {"orch": {}, "shell": {}}})
    assert "mcp_config_mismatch" in codes(agy, dataclasses.replace(launch, files=files))
    files[spec.home / MCP_CONFIG_REL] = "{not json"
    assert "mcp_config_invalid" in codes(agy, dataclasses.replace(launch, files=files))
    files = {k: v for k, v in launch.files.items() if k.name != "agy-settings.json"}
    assert "settings_not_written" in codes(agy, dataclasses.replace(launch, files=files))


def test_precheck_refuses_files_inside_workdir(agy, tmp_path):
    spec = make_spec(tmp_path, state_dir=tmp_path / "work" / ".state")
    launch = agy.build_launch(spec)
    found = [p for p in agy.precheck(launch) if p.code == pc.FILE_INSIDE_WORKDIR]
    assert found, "settings and log under workdir must be refused"


def test_check_disk_settings(tmp_path):
    agy = AgyAdapter()
    assert agy.check_disk_settings('\ufeff{"toolPermission": "always-proceed"}') == []
    assert pcodes(agy.check_disk_settings('{"modelProvider": "gemini"}')) == {"model_provider_set"}
    assert pcodes(agy.check_disk_settings('{"useG1Credits": true}')) == {"g1_credits_enabled"}
    assert pcodes(agy.check_disk_settings("[1]")) == {"settings_invalid"}
    assert AgyAdapter(allow_google_ai_credits=True).check_disk_settings('{"useG1Credits": true}') == []


# ------------------------------------------------------------- stdout parsing


def test_parse_r1_normal(agy):
    events = events_of(agy, "synthetic_r1_normal.jsonl")
    init = events[0]
    assert isinstance(init, Init)
    assert init.permission_mode == "accept-edits"
    assert init.model == "gemini-3.1-pro"
    assert init.session_id == "synthetic-conv-r1"
    assert init.cli_version == "1.5.24"
    assert "run_command" in init.tools and init.mcp_servers == ()
    assert init.auth_source is None
    texts = [e.text for e in events if isinstance(e, Text)]
    assert "".join(texts) == "I will add the function and run the tests."
    uses = [e for e in events if isinstance(e, ToolUse)]
    assert [u.name for u in uses] == ["write_to_file", "run_command", "run_command"]  # once per call
    assert uses[0].input == {"TargetFile": "/synthetic/workdir/src/add.py"}
    results = [e for e in events if isinstance(e, ToolResult)]
    assert [r.is_error for r in results] == [False, True, False]
    assert [r.tool_use_id for r in results] == ["2", "3", "4"]
    result = events[-1]
    assert isinstance(result, Result)
    assert result.is_error is False and result.subtype is None
    assert result.usage.input_tokens == 12000
    assert result.usage.output_tokens == 800
    assert result.usage.cache_read_tokens == 9000
    assert result.usage.thinking_tokens == 300
    assert result.served_models == () and result.cost_usd is None
    assert result.denials == ()
    assert result.num_turns == 1
    assert result.text == "Added add() and the test passes."


def test_parse_r0_structured(agy):
    events = events_of(agy, "synthetic_r0_plan_structured.jsonl")
    assert events[0].permission_mode == "plan"
    result = events[-1]
    assert result.structured == {"verdict": "pass", "reasons": ["tests cover the new branch"]}
    assert result.is_error is False


def test_parse_structured_output_given_as_string(agy):
    line = json.dumps({"type": "result", "status": "SUCCESS", "structured_output": '{"verdict": "fail"}'})
    (result,) = agy.parse_stdout_line(line)
    assert result.structured == {"verdict": "fail"}


def test_parse_denied_actions_exit0(agy):
    events = events_of(agy, "synthetic_denied_actions.jsonl")
    result = events[-1]
    assert isinstance(result, Result)
    assert result.is_error is False  # exit 0 and SUCCESS, but not complete (§7.2)
    assert len(result.denials) == 1 and result.denials[0]["tool"] == "run_command"
    assert exit_code_events(0, saw_result=True) == []
    denied_use = [e for e in events if isinstance(e, ToolResult)]
    assert denied_use and denied_use[0].is_error


def test_parse_print_timeout(agy):
    result = events_of(agy, "synthetic_print_timeout.jsonl")[-1]
    assert result.subtype == "print_timeout" and result.is_error
    errors = agy.parse_stderr((FIX / "synthetic_print_timeout.stderr.txt").read_text())
    assert [(e.kind, e.source) for e in errors] == [(ErrorKind.TIMEOUT, "stderr")]
    assert exit_code_events(3, saw_result=True, saw_agy_error=True) == []


def test_parse_exit3_429(agy):
    result = events_of(agy, "synthetic_exit3_429.jsonl")[-1]
    assert result.is_error and result.subtype == "error"
    (err,) = agy.parse_stderr((FIX / "synthetic_exit3_429.stderr.txt").read_text())
    assert isinstance(err, Error)
    assert err.kind is ErrorKind.RATE_LIMIT and err.http_status == 429 and err.source == "stderr"
    assert "exhausted" in err.message


def test_parse_auth_failure(agy):
    result = events_of(agy, "synthetic_auth_failure.jsonl")[-1]
    assert result.is_error
    (err,) = agy.parse_stderr((FIX / "synthetic_auth_failure.stderr.txt").read_text())
    assert err.kind is ErrorKind.AUTH and err.http_status == 401
    (login,) = agy.parse_stderr(
        "Print mode: not logged in and no controlling terminal; cannot complete login"
    )
    assert login.kind is ErrorKind.AUTH


@pytest.mark.parametrize(
    "line",
    [
        "",
        "   ",
        "not json",
        "{",
        "[]",
        "null",
        "42",
        '{"type": 5}',
        '{"type": "usage_update", "usage": {}}',
        '{"type": "init", "tools": "x", "mcp_servers": 3}',
        '{"type": "result", "usage": "x", "denied_actions": {}, "num_turns": "1"}',
        '{"type": "step_update", "tool_info": "x"}',
        '{"type": "step_update", "step_update": {"tool_info": {"name": 1}}}',
    ],
)
def test_parse_never_raises(agy, line):
    events = agy.parse_stdout_line(line)
    assert isinstance(events, list)
    assert bool(events) == bool(line.strip()), line  # blank lines are skipped, nothing else is dropped


def test_parse_unknown_kept(agy):
    (ev,) = agy.parse_stdout_line('{"type": "usage_update", "usage": {"input_tokens": 1}}')
    assert isinstance(ev, Unknown) and ev.raw["type"] == "usage_update"


def test_parse_event_key_and_mcp_shapes(agy):
    (init,) = agy.parse_stdout_line(
        json.dumps({"event": "init", "permission_mode": "plan", "mcp_servers": {"orch": "connected"}})
    )
    assert init.mcp_servers == (McpServer(name="orch", status="connected"),)
    (init2,) = agy.parse_stdout_line(
        json.dumps(
            {"type": "init", "mcp_servers": [{"name": "orch", "status": "failed"}], "tools": [{"name": "a"}]}
        )
    )
    assert init2.mcp_servers[0].status == "failed" and init2.tools == ("a",)


def test_in_progress_steps_are_coalesced(agy):
    running = {
        "type": "step_update",
        "step_index": 7,
        "step_type": "tool_call",
        "status": "CORTEX_STEP_STATUS_RUNNING",
        "tool_info": {"name": "run_command"},
    }
    assert agy.parse_stdout_line(json.dumps(running)) == []
    done = {**running, "status": "CORTEX_STEP_STATUS_DONE"}
    kinds = [type(e) for e in agy.parse_stdout_line(json.dumps(done))]
    assert kinds == [ToolUse, ToolResult]


def test_model_text_never_becomes_an_error(agy):
    # §4.4: only CLI error events count, never response text.
    line = json.dumps({"type": "step_update", "step_index": 1, "delta": "AGY_ERROR: 429 RESOURCE_EXHAUSTED"})
    assert all(not isinstance(e, Error) for e in agy.parse_stdout_line(line))
    assert agy.parse_stderr("some log line mentioning 429 RESOURCE_EXHAUSTED") == []


# ------------------------------------------------------------- error classification


@pytest.mark.parametrize(
    ("payload", "kind"),
    [
        ({"status": "RESOURCE_EXHAUSTED", "code": 429}, ErrorKind.RATE_LIMIT),
        ({"short_error": "429 Too Many Requests"}, ErrorKind.RATE_LIMIT),
        ({"code": 8, "short_error": "resource exhausted"}, ErrorKind.RATE_LIMIT),
        (
            {"status": "RESOURCE_EXHAUSTED", "short_error": "You have exhausted your quota on this model."},
            ErrorKind.QUOTA,
        ),
        ({"short_error": "weekly quota reached"}, ErrorKind.QUOTA),
        ({"short_error": "Your AI credits balance is too low to continue."}, ErrorKind.CREDITS_REQUIRED),
        ({"short_error": "Your organization's prepaid balance is insufficient."}, ErrorKind.BILLING),
        ({"status": "UNAUTHENTICATED", "code": 401}, ErrorKind.AUTH),
        ({"status": "PERMISSION_DENIED", "code": 403, "short_error": "login required"}, ErrorKind.AUTH),
        (
            {"status": "NOT_FOUND", "code": 404, "short_error": "model gemini-9 not found"},
            ErrorKind.MODEL_NOT_FOUND,
        ),
        ({"short_error": "response blocked by safety filters"}, ErrorKind.CONTENT_BLOCKED),
        ({"status": "UNAVAILABLE", "code": 503}, ErrorKind.SERVER),
        ({"code": 500}, ErrorKind.SERVER),
        ({"short_error": "dial tcp: lookup example.invalid: no such host"}, ErrorKind.NETWORK),
        ({"status": "INVALID_ARGUMENT", "code": 400}, ErrorKind.INVALID_REQUEST),
        ({"short_error": "print timeout after 5m0s", "tasks": []}, ErrorKind.TIMEOUT),
        ({"short_error": "something odd"}, ErrorKind.UNKNOWN),
        ("plain text 429", ErrorKind.RATE_LIMIT),
    ],
)
def test_classify_agy_error(payload, kind):
    got, _, _ = classify_agy_error(payload)
    assert got is kind


def test_stderr_unparseable_agy_error_kept(agy):
    (err,) = agy.parse_stderr("AGY_ERROR: {broken")
    assert err.kind is ErrorKind.UNKNOWN and err.source == "stderr"


def test_exit_code_events():
    (e,) = exit_code_events(3, saw_result=True)
    assert e.kind is ErrorKind.UNKNOWN and e.source == "exit" and "AGY_ERROR" in e.message
    assert exit_code_events(3, saw_result=False, saw_agy_error=True) == []
    (missing,) = exit_code_events(0, saw_result=False)
    assert missing.kind is ErrorKind.UNKNOWN
    (usage_err,) = exit_code_events(2, saw_result=False)
    assert usage_err.kind is ErrorKind.HARNESS  # agy refused our argv (§5)
    assert exit_code_events(1, saw_result=False)[0].message == "exit 1"


# ------------------------------------------------------------- check_init


def init_from(agy: AgyAdapter, **fields) -> Init:
    (init,) = agy.parse_stdout_line(json.dumps({"type": "init", **fields}))
    return init


def test_check_init_ok(agy, tmp_path):
    spec = make_spec(tmp_path)
    launch = agy.build_launch(spec)
    init = init_from(
        agy,
        permission_mode="accept-edits",
        model="gemini-3.1-pro",
        cwd=str(spec.workdir),
        tools=["run_command"],
        mcp_servers=[],
    )
    assert agy.check_init(init, launch) == []
    upper = init_from(agy, permission_mode="AGENT_MODE_ACCEPT_EDITS", cwd="file://" + str(spec.workdir))
    assert agy.check_init(upper, launch) == []


def test_check_init_mode_fallback_detected(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path))
    # agy keeps going in the default mode when the sandbox is unavailable (§7.1)
    got = pcodes(agy.check_init(init_from(agy, permission_mode="default"), launch))
    assert got == {"permission_mode_mismatch"}
    assert pcodes(agy.check_init(init_from(agy), launch)) == {"init_permission_mode_missing"}
    unsandboxed = init_from(agy, permission_mode="accept-edits", sandbox_status={"available": False})
    assert pcodes(agy.check_init(unsandboxed, launch)) == {"sandbox_unavailable"}


@pytest.mark.parametrize("role", [Role.R1, Role.R0, Role.COMMANDER])
def test_launch_carries_the_versions_orch_followed(agy, tmp_path, role):
    """Owner decision 3: an auto-promoted version (orch.cliver) reaches check_init via the launch."""
    followed = frozenset({"1.5.25"})
    launch = agy.build_launch(make_spec(tmp_path, role, allowed_cli_versions=followed))
    assert launch.allowed_cli_versions == followed
    assert agy.build_launch(make_spec(tmp_path, role)).allowed_cli_versions == frozenset()


def test_check_init_accepts_a_version_orch_followed(agy, tmp_path):
    spec = make_spec(tmp_path, allowed_cli_versions=frozenset({"1.5.25"}))
    launch = agy.build_launch(spec)
    fields = dict(permission_mode="accept-edits", cwd=str(spec.workdir), mcp_servers=[])
    for ok in ("1.5.25", "agy 1.5.25", "1.5.24"):
        assert agy.check_init(init_from(agy, version=ok, **fields), launch) == [], ok
    bad = agy.check_init(init_from(agy, version="1.5.26", **fields), launch)
    assert [(p.code, p.detail) for p in bad] == [(pc.CLI_VERSION_UNTESTED, "1.5.26")]
    # Without the set (a hand-built launch, or the version was rolled back) it is refused.
    plain = agy.build_launch(make_spec(tmp_path))
    refused = agy.check_init(init_from(agy, version="1.5.25", **fields), plain)
    assert pcodes(refused) == {pc.CLI_VERSION_UNTESTED}
    # Every other drift check stays.
    drift = init_from(agy, version="1.5.25", permission_mode="default", cwd="/elsewhere", mcp_servers=[])
    assert pcodes(agy.check_init(drift, launch)) == {"permission_mode_mismatch", "cwd_mismatch"}


def test_check_init_mcp_model_cwd(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path))
    init = init_from(
        agy,
        permission_mode="accept-edits",
        model="gemini-2.5-flash",
        mcp_servers=["github"],
        cwd="/elsewhere",
    )
    assert pcodes(agy.check_init(init, launch)) == {
        "mcp_not_allowed",
        "model_mismatch",
        "cwd_mismatch",
    }


def test_check_init_commander(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER))
    ok = init_from(
        agy, permission_mode="plan", mcp_servers=["orch"], tools=["orch/list_cards", "mcp_orch_send"]
    )
    assert agy.check_init(ok, launch) == []
    bad = init_from(
        agy, permission_mode="plan", mcp_servers=["orch"], tools=["orch/list_cards", "run_command"]
    )
    problems = agy.check_init(bad, launch)
    assert pcodes(problems) == {pc.COMMANDER_FORBIDDEN_TOOL} and len(problems) == 1
    assert "run_command" in problems[0].detail


# ------------------------------------------------------------- role drives the checks


@pytest.mark.parametrize("role", list(Role))
def test_launch_carries_its_role(agy, tmp_path, role):
    assert agy.build_launch(make_spec(tmp_path, role=role)).role is role


def set_mode(launch: Launch, mode: str) -> Launch:
    argv = list(launch.argv)
    argv[argv.index("--mode") + 1] = mode
    return replace_argv(launch, argv)


def test_precheck_mode_must_match_role(agy, tmp_path):
    r1 = set_mode(agy.build_launch(make_spec(tmp_path)), "plan")
    # R1 settings stay checked as R1: the role, not --mode, picks the profile.
    assert pcodes(agy.precheck(r1)) == {pc.ROLE_MODE_MISMATCH}
    r0 = set_mode(agy.build_launch(make_spec(tmp_path, role=Role.R0)), "accept-edits")
    assert pcodes(agy.precheck(r0)) == {pc.ROLE_MODE_MISMATCH}
    # Without a role the fallback infers it from --mode: R1 settings under plan look
    # like R0 without lockdown rules; R0 settings under accept-edits miss R1's toolPermission.
    assert pcodes(agy.precheck(dataclasses.replace(r1, role=None))) == {pc.LOCKDOWN_DENY_MISSING}
    assert pcodes(agy.precheck(dataclasses.replace(r0, role=None))) == {pc.TOOL_PERMISSION}


def test_precheck_r0_needs_sandbox_flag_and_terminal_sandbox(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path, role=Role.R0))
    no_flag = replace_argv(launch, drop_flag(launch.argv, "--sandbox", with_value=False))
    assert pcodes(agy.precheck(no_flag)) == {pc.SANDBOX_MISSING}
    assert pcodes(agy.precheck(rewrite_settings(launch, enableTerminalSandbox=False))) == {
        pc.TERMINAL_SANDBOX_OFF
    }
    # Fallback without a role: plan mode and no orch server infer R0, same check.
    assert pcodes(agy.precheck(dataclasses.replace(no_flag, role=None))) == {pc.SANDBOX_MISSING}


def test_precheck_relabelled_launch_uses_the_role_profile(agy, tmp_path):
    """A commander launch labelled R1 fails R1's mode, sandbox and settings locks."""
    launch = dataclasses.replace(agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER)), role=Role.R1)
    assert pcodes(agy.precheck(launch)) == {
        pc.ROLE_MODE_MISMATCH,
        pc.SANDBOX_MISSING,
        pc.TERMINAL_SANDBOX_OFF,
        pc.TOOL_PERMISSION,
    }


def test_check_init_commander_lock_follows_role(agy, tmp_path):
    bad = init_from(
        agy, permission_mode="plan", mcp_servers=["orch"], tools=["orch/list_cards", "run_command"]
    )
    commander = agy.build_launch(make_spec(tmp_path, role=Role.COMMANDER))
    # The lock holds without the expected_mcp marker the old inference used.
    no_marker = dataclasses.replace(commander, expected_mcp=frozenset())
    assert pcodes(agy.check_init(bad, no_marker)) == {pc.COMMANDER_FORBIDDEN_TOOL, pc.MCP_NOT_ALLOWED}
    # Fallback for a Launch without a role: expected_mcp == {"orch"} marks the commander.
    assert pcodes(agy.check_init(bad, dataclasses.replace(commander, role=None))) == {
        pc.COMMANDER_FORBIDDEN_TOOL
    }
    assert pcodes(agy.check_init(bad, dataclasses.replace(no_marker, role=None))) == {pc.MCP_NOT_ALLOWED}


def test_check_init_mode_comes_from_role(agy, tmp_path):
    launch = set_mode(agy.build_launch(make_spec(tmp_path)), "plan")
    init = init_from(agy, permission_mode="plan")
    assert pcodes(agy.check_init(init, launch)) == {pc.PERMISSION_MODE_MISMATCH}
    # Without a role the argv --mode is the expectation, as before.
    assert agy.check_init(init, dataclasses.replace(launch, role=None)) == []


# ------------------------------------------------------------- sandbox state in init


@pytest.mark.parametrize(
    ("fields", "state"),
    [
        ({}, None),
        ({"sandbox_available": False}, "unavailable"),
        ({"sandbox_available": True}, "available"),
        ({"sandbox_status": {"available": False, "unavailable_reason": "no user namespaces"}}, "unavailable"),
        ({"sandbox_status": {"available": True}}, "available"),
        ({"sandbox": {"enabled": True}}, "enabled"),
        ({"sandbox": "Enabled"}, "enabled"),
        ({"sandbox": "off"}, "disabled"),
        ({"sandbox": False}, "disabled"),
        ({"sandbox": 3}, None),
    ],
)
def test_init_sandbox_state(agy, fields, state):
    assert init_from(agy, permission_mode="accept-edits", **fields).sandbox == state


def test_check_init_reads_the_sandbox_field_not_raw(agy, tmp_path):
    launch = agy.build_launch(make_spec(tmp_path))
    base = dict(harness="agy", permission_mode="accept-edits", cwd=str(launch.cwd))
    for state in ("unavailable", "disabled"):
        assert pcodes(agy.check_init(Init(**base, sandbox=state), launch)) == {pc.SANDBOX_UNAVAILABLE}
    for state in (None, "enabled", "available"):
        assert agy.check_init(Init(**base, sandbox=state), launch) == []
    # Read-only roles are not refused on the field: plan mode cannot write (mode check covers fallback).
    r0 = agy.build_launch(make_spec(tmp_path, role=Role.R0))
    r0_init = Init(harness="agy", permission_mode="plan", cwd=str(r0.cwd), sandbox="unavailable")
    assert agy.check_init(r0_init, r0) == []


# ------------------------------------------------------------- harness errors


@pytest.mark.parametrize(
    "line",
    [
        "--mode accept-edits is unavailable (terminal sandbox unavailable), continuing in the default mode",
        "Warning: 'auto' mode unavailable: terminal sandbox is not available on this host",
    ],
)
def test_stderr_sandbox_fallback_is_harness(agy, line):
    (err,) = agy.parse_stderr(line + "\n")
    assert err.kind is ErrorKind.HARNESS and err.source == "stderr" and err.message == line


def test_usage_thinking_tokens(agy):
    usage = {"output_tokens": 5, "thinking_tokens": 7}
    line = json.dumps({"type": "result", "status": "SUCCESS", "usage": usage})
    (res,) = agy.parse_stdout_line(line)
    assert res.usage == Usage(output_tokens=5, thinking_tokens=7)
    (res,) = agy.parse_stdout_line(json.dumps({"type": "result", "usage": {"thinking_tokens": "x"}}))
    assert res.usage.thinking_tokens == 0


# ------------------------------------------------------------- stream input and usage


def test_encode_user_message(agy):
    line = agy.encode_user_message('event batch:\n{"card": "C1"} 한글')
    # WorkerAdapter contract: one line, no trailing newline; send_line adds it.
    assert "\n" not in line and "\r" not in line
    assert "\r" not in agy.encode_user_message("a\r\nb")
    obj = json.loads(line)
    assert obj == {"event": "user", "message": {"content": 'event batch:\n{"card": "C1"} 한글'}}


def test_parse_usage_fixture():
    buckets = parse_usage((FIX / "synthetic_usage.json").read_text())
    by = {(b.group, b.window): b for b in buckets}
    assert set(by) == {
        ("Gemini models", "five_hour"),
        ("Gemini models", "weekly"),
        ("Claude models", "five_hour"),
        ("Claude models", "weekly"),
    }
    assert by["Gemini models", "five_hour"].remaining == pytest.approx(0.625)
    assert by["Claude models", "weekly"].remaining == 0.0
    assert by["Gemini models", "weekly"].resets_at == datetime(2026, 12, 9, tzinfo=UTC).timestamp()


def test_parse_usage_stream_and_errors():
    stream = '{"type": "start"}\n' + json.dumps(
        {"groups": [{"name": "g", "buckets": [{"name": "Weekly", "used_percentage": 25}]}]}
    )
    (b,) = parse_usage(stream)
    assert b.window == "weekly" and b.remaining == pytest.approx(0.75) and b.resets_at is None
    for bad in ("", "nope", "[]", '{"groups": 1}'):
        with pytest.raises(ValueError):
            parse_usage(bad)


def test_usage_argv():
    assert AgyAdapter.usage_argv("/opt/agy") == ("/opt/agy", "usage", "--output-format", "json")


# --------------------------------------------------------- protected dirs (§19.1)


def protected_spec(tmp_path: Path, role: Role, *, inside: bool = False) -> tuple[AgyAdapter, LaunchSpec]:
    """Adapter with a control dir and a state root; the attempt lives under the state root."""
    control, root = tmp_path / "control", tmp_path / "stateroot"
    agy = AgyAdapter(protected_dirs=(control, root))
    spec = make_spec(tmp_path, role=role, state_dir=root / "attempts" / "A1")
    if inside:
        work, tmp = root / "worktrees" / "A1", root / "attempts" / "A1" / "tmp"
        work.mkdir(parents=True)
        tmp.mkdir(parents=True)
        spec = dataclasses.replace(spec, workdir=work, tmpdir=tmp)
    return agy, spec


@pytest.mark.parametrize("role", list(Role))
def test_protected_dirs_denied_for_every_role(tmp_path, role):
    agy, spec = protected_spec(tmp_path, role)
    launch = agy.build_launch(spec)
    deny = settings_of(launch)["permissions"]["deny"]
    for d in (tmp_path / "control", tmp_path / "stateroot", spec.state_dir):
        assert f"read_file({d})" in deny
        assert f"read_file({d}/**)" in deny
        assert (f"write_file({d}/**)" in deny) is (role is Role.R1)
    if role is not Role.R1:
        assert "write_file(*)" in deny
    assert settings_of(launch)["permissions"]["allow"] == []
    assert agy.precheck(launch) == []


def test_default_protected_dirs_are_the_managers_own(tmp_path):
    home = Path.home()
    deny = settings_of(AgyAdapter().build_launch(make_spec(tmp_path)))["permissions"]["deny"]
    assert f"read_file({home}/.config/agent-orchestrator/**)" in deny
    assert f"read_file({home}/.local/state/agent-orchestrator/**)" in deny


@pytest.mark.parametrize("role", [Role.R0, Role.R1])
def test_protected_dir_reopens_only_the_attempts_own_paths(tmp_path, role):
    agy, spec = protected_spec(tmp_path, role, inside=True)
    launch = agy.build_launch(spec)
    perms = settings_of(launch)["permissions"]
    root = tmp_path / "stateroot"
    # The state root that holds orch.db, logs and other worktrees stays denied.
    assert f"read_file({root}/**)" in perms["deny"]
    expected = {f"read_file({spec.workdir}/**)", f"read_file({spec.tmpdir}/**)"}
    assert expected <= set(perms["allow"])
    assert all(str(spec.workdir) in r or str(spec.tmpdir) in r for r in perms["allow"])
    assert any(r.startswith("write_file(") for r in perms["allow"]) is (role is Role.R1)
    assert agy.precheck(launch) == []


@pytest.mark.parametrize("role", list(Role))
def test_precheck_refuses_missing_protected_deny(tmp_path, role):
    agy, spec = protected_spec(tmp_path, role)
    launch = agy.build_launch(spec)
    perms = settings_of(launch)["permissions"]
    root = tmp_path / "stateroot"
    deny = [r for r in perms["deny"] if r != f"read_file({root}/**)"]
    found = [p for p in agy.precheck(rewrite_settings(launch, permissions={**perms, "deny": deny}))]
    assert pcodes(found) == {pc.LOCKDOWN_DENY_MISSING}
    assert f"read_file({root}/**)" in found[0].detail


def test_precheck_refuses_reopening_another_path(tmp_path):
    agy, spec = protected_spec(tmp_path, Role.R1, inside=True)
    launch = agy.build_launch(spec)
    perms = settings_of(launch)["permissions"]
    other = tmp_path / "stateroot" / "worktrees" / "A2"
    bad = {**perms, "allow": [*perms["allow"], f"read_file({other}/**)"]}
    assert codes(agy, rewrite_settings(launch, permissions=bad)) == {pc.PERMISSIONS_ALLOW_NOT_EMPTY}
    # R0 may not re-open writes even on its own workdir.
    (tmp_path / "r0").mkdir()
    agy0, spec0 = protected_spec(tmp_path / "r0", Role.R0, inside=True)
    launch0 = agy0.build_launch(spec0)
    perms0 = settings_of(launch0)["permissions"]
    bad0 = {**perms0, "allow": [*perms0["allow"], f"write_file({spec0.workdir}/**)"]}
    assert codes(agy0, rewrite_settings(launch0, permissions=bad0)) == {pc.PERMISSIONS_ALLOW_NOT_EMPTY}
