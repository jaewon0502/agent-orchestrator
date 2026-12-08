"""Recorded paid runs under tests/fixtures/recorded/ (DESIGN §14 P0, §6.4).

The first paid run of claude 2.1.337 (2026-12-07) is kept as redacted recordings in
``claude-2.1.337/``, apart from ``claude/`` where ``--record-fixtures`` writes; the agy
1.5.25 runs of that day (the fresh-HOME login prompts and the fourth batch in orch's
login home) likewise in ``agy-1.5.25/``, apart from ``agy/``, with the owner's run of
2026-12-08 (``agy-home-carryover-plant``/``-ask``, ``agy-link-read``). The
repository is public: every file must be free of home paths, temp paths, sockets,
emails, tokens, raw ids and account-limit metadata (Claude ``rate_limit_info`` values,
agy ``agy usage`` remaining fractions and reset times: ``checks.redact_limits``). The
agy account queries of that day (``agy/agy-usage-shape``, ``agy/agy-models``, agy
1.5.25) pin down the real ``agy usage`` and ``agy models`` shapes. The claude
recordings also pin down what that run showed: under
the scrub every init said "default" (``claude.PERMISSION_MODE``), only the R0 runs,
which then passed ``--permission-mode plan``, warned on stderr that the mode was forced,
R1 inits reported the settings file's sandbox, and today's launch differs from that
run's only in the dropped ``--permission-mode`` (and the settings file).
"""

from __future__ import annotations

import dataclasses
import json
import re
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as cl
from orch.adapters.base import Credential, LaunchSpec, Role
from orch.dev import checks as ck
from orch.mcp import server as mcp_server
from orch.mcp import tools as mcp_tools
from orch.types import Error, ErrorKind, Init, RateLimit, Result, Text

RECORDED = Path(__file__).parent / "fixtures" / "recorded"
CLAUDE = RECORDED / "claude-2.1.337"  # frozen; a paid rerun writes recorded/claude/
AGY = RECORDED / "agy-1.5.25"  # frozen; a paid rerun writes recorded/agy/
FILES = sorted(p for p in RECORDED.rglob("*") if p.is_file())
CLAUDE_IDS = sorted(p.name.removesuffix(".meta.json") for p in CLAUDE.glob("*.meta.json"))

#: Host paths. A recording holds only the placeholders of ``checks._path_replacements``
#: ("/orch-p0/attempt/home/...", "/orch-p0/attempt/tmp/..." are fine), so a match must
#: start a path, not continue one.
_LOCAL_PATH = re.compile(r"(?<![\w.-])/(?:Users|home|private|var/folders|tmp|root)/|\.sock\b")
_PLACEHOLDER = re.compile(r"^<[a-z]{1,24}-\d+>$")
ATTEMPT = Path("/orch-p0/attempt")


def _strings(value, key=None):
    if isinstance(value, dict):
        for k, v in value.items():
            yield from _strings(v, k)
    elif isinstance(value, list):
        for v in value:
            yield from _strings(v, key)
    elif isinstance(value, str):
        yield key, value


def _json_docs(path: Path) -> list:
    text = path.read_text(encoding="utf-8")
    if path.name.endswith(".meta.json"):
        return [json.loads(text)]
    if path.suffix == ".jsonl":  # a text answer (agy models) is recorded line by line too
        docs = []
        for line in text.splitlines():
            try:
                docs.append(json.loads(line))
            except ValueError:
                continue
        return docs
    return []


def test_there_are_claude_recordings():
    assert len(CLAUDE_IDS) == 11
    for cid in CLAUDE_IDS:
        for suffix in (".jsonl", ".stderr.txt", ".meta.json"):
            assert (CLAUDE / f"{cid}{suffix}").is_file(), (cid, suffix)


def _private_values(path: Path, text: str) -> list[str]:
    """What a public recording must not hold; empty when it is clean."""
    found: list[str] = []
    if _LOCAL_PATH.findall(text):
        found.append("local path")
    if ck._redactor([]).find(text):
        found.append("token, key or email")
    # HOME, its realpath and the user name as a word (a path split over two streamed
    # chunks keeps "rs/<name>/..." without a whole "/Users/").
    found += ck.local_leaks(text)
    if ck._UUID_RE.findall(text) or ck._PREFIXED_ID_RE.findall(text):
        found.append("raw id")
    # A Google OAuth URL (agy 1.5.25's login prompt): per-login code_challenge, state and
    # client_id values. Re-redact with `orch-p0 fixtures redact <path>`.
    if ck.redact_oauth_urls(text) != text or "accounts.google.com/o/oauth2" in text:
        found.append("OAuth URL")
    # Account-limit metadata: only the LIMIT_* placeholders (re-redact with
    # `orch-p0 fixtures redact <path>`).
    if ck.redact_limit_text(text) != text:
        found.append("account-limit metadata in text")
    for doc in _json_docs(path):
        for key, value in _strings(doc):
            if ck.IdPlaceholders._key_kind(key, value) is not None and not _PLACEHOLDER.match(value):
                found.append(f"id {key}")
        if ck.redact_limits(doc) != doc:
            found.append("account-limit metadata")
    return found


@pytest.mark.parametrize("path", FILES, ids=lambda p: p.name)
def test_recording_holds_no_private_values(path: Path):
    assert _private_values(path, path.read_text(encoding="utf-8")) == [], path.name


def test_the_privacy_check_catches_an_oauth_url(tmp_path):
    url = (
        "https://accounts.google.com/o/oauth2/auth?access_type=offline&client_id=1234-abc.apps.example"
        "&code_challenge=AbCdEf123_-x&code_challenge_method=S256&state=XyZ123abc&response_type=code"
    )
    stderr = tmp_path / "x.stderr.txt"
    stderr.write_text("", encoding="utf-8")  # a stderr file has no JSON documents
    assert _private_values(
        stderr, f"Authentication required. Please visit the URL to log in:\n  {url}\n"
    ) == ["OAuth URL"]
    assert _private_values(stderr, "split: ?code_challenge=AbCdEf123&state=XyZ\n") == ["OAuth URL"]
    clean = ck.redact_oauth_urls(f"visit {url}\nthen ?state=abc&x=1")
    assert clean == "visit <oauth-url>\nthen ?state=<redacted>&x=1"
    assert ck.redact_oauth_urls(clean) == clean
    assert _private_values(stderr, clean) == []


def test_the_privacy_check_catches_a_split_home_path(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", "/Users/someone-p0")
    jsonl = tmp_path / "x.jsonl"
    jsonl.write_text("", encoding="utf-8")
    assert _private_values(jsonl, '{"text_delta": "rs/someone-p0/.local/state/x"}\n') == ["user name"]
    assert _private_values(jsonl, '{"text_delta": "/orch-p0/user-home/.local/state/x"}\n') == []


def test_oauth_url_inside_a_json_string_with_escaped_ampersands(tmp_path):
    # Go's JSON encoder writes "&" as &: the query values behind it are the URL's too.
    line = (
        '{"event":"result","result":{"error":"visit https://accounts.google.com/o/oauth2/v2/auth'
        '?client_id=9-x.apps\\u0026code_challenge=Q1w2E3\\u0026state=Z9z"}}'
    )
    clean = ck.redact_oauth_urls(line)
    assert "Q1w2E3" not in clean and "Z9z" not in clean and "<oauth-url>" in clean
    assert ck.redact_oauth_urls(clean) == clean
    # A recording that kept only the tail of such a URL is caught.
    stderr = tmp_path / "x.stderr.txt"
    stderr.write_text("", encoding="utf-8")
    assert _private_values(stderr, "<oauth-url>\\u0026code_challenge=Q1w2E3\n") == ["OAuth URL"]
    paths = ck.write_recording(
        tmp_path, "agy-escaped", stdout_lines=[line], stderr_text="", meta={"check": "agy-escaped"}
    )
    for p in paths:
        text = p.read_text(encoding="utf-8")
        assert "Q1w2E3" not in text and "Z9z" not in text, p.name


def test_write_recording_replaces_oauth_urls(tmp_path):
    url = "https://accounts.google.com/o/oauth2/auth?client_id=9-x&code_challenge=Q1w2E3&state=Z9"
    paths = ck.write_recording(
        tmp_path,
        "agy-login",
        stdout_lines=[json.dumps({"event": "result", "result": {"error": f"visit {url}"}})],
        stderr_text=f"Authentication required. Please visit the URL to log in:\n  {url}\n",
        meta={"check": "agy-login"},
    )
    for p in paths:
        text = p.read_text(encoding="utf-8")
        assert "accounts.google.com" not in text and "Q1w2E3" not in text, p.name
    assert "<oauth-url>" in (tmp_path / "agy-login.stderr.txt").read_text(encoding="utf-8")


# ------------------------------------------------------------- agy 1.5.25, the paid P0 run


def _agy_events(name: str) -> list:
    adapter = agy_mod.AgyAdapter()
    lines = (AGY / f"{name}.jsonl").read_text(encoding="utf-8").splitlines()
    return [e for line in lines for e in adapter.parse_stdout_line(line)]


def test_recorded_agy_stream_is_nested_and_parsed():
    """1.5.25 puts the payload under the event's name: {"event": "init", "init": {...}}."""
    events = _agy_events("agy-home-mode-user")
    init = next(e for e in events if isinstance(e, Init))
    assert init.permission_mode == "request-review"
    assert init.model == "gemini-4-neon-medium"
    assert init.cwd == "/orch-p0/attempt/work"
    assert "run_command" in init.tools and "write_to_file" in init.tools
    assert init.session_id == "<session-1>"
    result = next(e for e in events if type(e).__name__ == "Result")
    assert result.is_error


#: Recorded agy runs whose answer was streamed (text_delta chunks) and ended in a result.
AGY_ANSWERED = {
    "agy-home-carryover-ask",
    "agy-home-carryover-plant",
    "agy-home-mode-login",
    "agy-link-read",
    "agy-r0-plan-json-schema",
    "agy-r1-protected-read",
    "agy-settings-merge",
    "agy-workspace-rules",
    "agy-workspace-rules-git",
    "agy-workspace-rules-plain",
}


def _recorded_deltas(name: str) -> list[str]:
    out = []
    for line in (AGY / f"{name}.jsonl").read_text(encoding="utf-8").splitlines():
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        step = obj.get("step_update") if isinstance(obj, dict) else None
        if isinstance(step, dict) and isinstance(step.get("text_delta"), str):
            out.append(step["text_delta"])
    return out


@pytest.mark.parametrize("name", sorted(p.name.removesuffix(".jsonl") for p in AGY.glob("*.jsonl")))
def test_recorded_agy_answer_chunks_are_text_events(name):
    """1.5.25 streams the model's answer as step_update "text_delta" chunks (empty ones
    too): every non-empty chunk is one Text event, in order, and where the run ended in a
    result its joined chunks are that result's response."""
    events = _agy_events(name)
    texts = [e.text for e in events if isinstance(e, Text)]
    assert texts == [d for d in _recorded_deltas(name) if d]
    results = [e for e in events if isinstance(e, Result)]
    answered = bool(texts) and bool(results) and bool(results[-1].text)
    assert answered == (name in AGY_ANSWERED)
    if answered:
        assert "".join(texts) == results[-1].text
    # §4.4: a step update (the model's text among them) never becomes an error.
    steps = [e for e in events if isinstance(e.raw, dict) and "step_update" in e.raw]
    assert not any(isinstance(e, Error) for e in steps)


def test_recorded_agy_user_home_run_was_stopped_by_orchs_own_init_check(tmp_path):
    """agy-home-mode-user (2026-12-07): agy's init said request-review while orch expected
    --mode plan, so orch stopped the run (init_check, SIGTERM) and agy then reported
    "trajectory not found". With today's R0 launch (no --mode, agentMode "") the same
    init passes the init check, apart from the cwd of that run."""
    meta = json.loads((AGY / "agy-home-mode-user.meta.json").read_text(encoding="utf-8"))
    assert meta["stop_reason"] == "init_check" and "--mode" in meta["argv"]
    stderr = (AGY / "agy-home-mode-user.stderr.txt").read_text(encoding="utf-8")
    assert "--mode plan has no effect while slash command expansion is disabled" in stderr
    assert "trajectory not found" in stderr
    init = next(e for e in _agy_events("agy-home-mode-user") if isinstance(e, Init))
    adapter = agy_mod.AgyAdapter()
    spec = LaunchSpec(
        role=Role.R0,
        exe="/orch-p0/bin/agy",
        workdir=ATTEMPT / "work",
        home=ATTEMPT / "home",
        state_dir=ATTEMPT / "state",
        tmpdir=ATTEMPT / "tmp",
        git_config_global=ATTEMPT / "state" / "gitconfig",
        model="gemini-4-neon-medium",
        credential=Credential(kind=agy_mod.CREDENTIAL_KIND),
        prompt="p0",
        login_home=tmp_path / "agy-home",
    )
    launch = adapter.build_launch(spec)
    assert "--mode" not in launch.argv
    assert adapter.check_init(init, launch) == []


@pytest.mark.parametrize(
    "name",
    [
        # The second batch ran with a fresh HOME; the fourth re-recorded the others in
        # orch's login home and kept a fresh-HOME run on purpose (agy-home-mode-fresh),
        # and the fifth (2026-12-08) re-recorded agy-settings-merge there too.
        "agy-home-mode-empty",
        "agy-home-mode-fresh",
    ],
)
def test_recorded_fresh_home_runs_read_as_login_required(name):
    """Every agy run of that day with a fresh HOME asked for a login (stderr), which is
    an auth error and, live, the runner's stop (login_prompt), not harness drift."""
    adapter = agy_mod.AgyAdapter()
    stderr = (AGY / f"{name}.stderr.txt").read_text(encoding="utf-8")
    assert adapter.login_prompt(stderr), name
    kinds = {e.kind for e in adapter.parse_stderr(stderr) if isinstance(e, Error)}
    events = _agy_events(name)
    kinds |= {e.kind for e in events if isinstance(e, Error)}
    assert ErrorKind.AUTH in kinds, name


def test_recorded_claude_rate_limit_utilization_from_unified_windows():
    """claude 2.1.337 puts utilization under unifiedWindows.<window> (values redacted to
    LIMIT_FRACTION in the recordings); the adapter reads it there too."""
    adapter = cl.ClaudeAdapter()
    seen = []
    for cid in CLAUDE_IDS:
        for line in (CLAUDE / f"{cid}.jsonl").read_text(encoding="utf-8").splitlines():
            seen += [e for e in adapter.parse_stdout_line(line) if isinstance(e, RateLimit)]
    assert seen
    for rl in seen:
        assert rl.utilization == ck.LIMIT_FRACTION and rl.window == "seven_day"
        assert rl.resets_at is not None
    event = dict(_RATE_LIMIT_EVENT)
    info = {k: v for k, v in event["rate_limit_info"].items() if k != "utilization"}
    rl = next(
        e
        for e in adapter.parse_stdout_line(json.dumps({**event, "rate_limit_info": info}))
        if isinstance(e, RateLimit)
    )
    assert rl.utilization == 0.81


# ------------------------------------------------------------- the launch of that run


def _meta(cid: str) -> dict:
    return json.loads((CLAUDE / f"{cid}.meta.json").read_text(encoding="utf-8"))


def _launch_like(cid: str):
    """Today's launch of the recorded check, built on the recorded attempt paths."""
    meta = _meta(cid)
    role = Role(meta["role"])
    argv = meta["argv"]
    kw: dict = {}
    if role is Role.COMMANDER:
        kw.update(
            stream_input=True,
            mcp_servers={"orch": mcp_server.server_config()},
            tools=tuple(sorted(mcp_tools.full_tool_names())),
        )
    else:
        kw["prompt"] = argv[-1]
        kw["tools"] = tuple(argv[argv.index("--tools") + 1].split(","))
    if "--json-schema" in argv:
        kw["json_schema"] = argv[argv.index("--json-schema") + 1]
    spec = LaunchSpec(
        role=role,
        exe="/orch-p0/bin/claude",
        workdir=ATTEMPT / "work",
        home=ATTEMPT / "home",
        state_dir=ATTEMPT / "state",
        tmpdir=ATTEMPT / "tmp",
        git_config_global=ATTEMPT / "state" / "gitconfig",
        model=argv[argv.index("--model") + 1],
        credential=Credential(kind="claude_oauth_token", value="p0-test-placeholder-value"),
        source_env={"PATH": "/usr/bin:/bin"},
        allowed_cli_versions=frozenset(),
        **kw,
    )
    safe = set(cl.DEFAULT_SAFE_MODE_ROLES) | ({role} if "--safe-mode" in argv else set())
    adapter = cl.ClaudeAdapter(safe_mode_roles=safe, protected_dirs=(), user_home=Path("/orch-p0/user-home"))
    return adapter, adapter.build_launch(spec)


#: Recorded checks that ran the role's own launch (no deliberate argv edit).
PLAIN = [
    "claude-commander-lock",
    "claude-commander-safe-mode",
    "claude-r0-lock-json-schema",
    "claude-r1-init-auth",
    "claude-r1-protected-read",
    "claude-r1-sandbox-write",
    "claude-sigint",
    "claude-settings-canary",
    "claude-workspace-rules",
]


def _without_mode_flag(argv: list[str]) -> list[str]:
    if "--permission-mode" not in argv:
        return list(argv)
    i = argv.index("--permission-mode")
    return [*argv[:i], *argv[i + 2 :]]


@pytest.mark.parametrize("cid", PLAIN)
def test_recorded_launch_is_todays_launch_without_the_mode_flag(cid):
    """No other argv change: the scrub alone explains the "default" inits."""
    adapter, today = _launch_like(cid)
    assert today.argv == ("/orch-p0/bin/claude", *_without_mode_flag(_meta(cid)["argv"]))
    assert "--permission-mode" not in today.argv
    assert today.env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"] == "1"
    assert adapter.precheck(today) == []


def _init(cid: str) -> Init:
    adapter = cl.ClaudeAdapter()
    for line in (CLAUDE / f"{cid}.jsonl").read_text(encoding="utf-8").splitlines():
        for ev in adapter.parse_stdout_line(line):
            if isinstance(ev, Init):
                return ev
    raise AssertionError(f"{cid}: no init")


#: Recordings the init check stopped only for the mode (claude-max-turns adds
#: ``--max-turns 1``, which check_init does not read).
STOPPED_FOR_THE_MODE = [
    c for c in PLAIN if c not in ("claude-settings-canary", "claude-commander-safe-mode")
] + ["claude-max-turns"]


@pytest.mark.parametrize("cid", STOPPED_FOR_THE_MODE)
def test_recorded_init_passes_todays_init_check(cid):
    """What stopped the first paid run was the expected mode; today's init check passes
    the same init, and any other mode still stops it."""
    adapter, launch = _launch_like(cid)
    init = _init(cid)
    assert init.permission_mode == "default" and init.cli_version == "2.1.337"
    assert adapter.check_init(init, launch) == []
    for mode in ("plan", "acceptEdits", "dontAsk"):
        drift = dataclasses.replace(init, permission_mode=mode)
        assert [p.code for p in adapter.check_init(drift, launch)] == [pc.PERMISSION_MODE_MISMATCH]


@pytest.mark.parametrize("cid", STOPPED_FOR_THE_MODE)
def test_recorded_init_sandbox_follows_the_settings_file(cid):
    """R1's settings file turns the sandbox on and every R1 init said so; R0 and the
    commander get none. An R1 init without it is the settings canary."""
    adapter, launch = _launch_like(cid)
    init = _init(cid)
    assert init.sandbox == ("enabled" if launch.role is Role.R1 else "disabled")
    if launch.role is Role.R1:
        off = dataclasses.replace(init, sandbox="disabled")
        assert [p.code for p in adapter.check_init(off, launch)] == [pc.SANDBOX_UNAVAILABLE]


def test_recorded_safe_mode_commander_lost_the_orch_server_and_tools():
    adapter, launch = _launch_like("claude-commander-safe-mode")
    init = _init("claude-commander-safe-mode")
    assert init.tools == () and init.mcp_servers == ()
    codes = {p.code for p in adapter.check_init(init, launch)}
    assert codes == {pc.TOOLS_MISMATCH, pc.MCP_NOT_CONNECTED}
    lock = _init("claude-commander-lock")  # the same launch without --safe-mode
    assert {s.name: s.status for s in lock.mcp_servers} == {"orch": "connected"}


def test_recorded_bare_run_is_still_caught_without_the_mode():
    """--bare started in "default" too, so the mode no longer tells it apart; its tool
    list does (Read only, no Glob or Grep), and claude-bare-detected still fails closed."""
    adapter, launch = _launch_like("claude-bare-detected")
    init = _init("claude-bare-detected")
    assert init.permission_mode == "default" and init.tools == ("Read",)
    assert [p.code for p in adapter.check_init(init, launch)] == [pc.TOOLS_MISMATCH]


def test_recorded_settings_canary_refused_to_start():
    events = [
        e
        for line in (CLAUDE / "claude-settings-canary.jsonl").read_text().splitlines()
        for e in cl.ClaudeAdapter().parse_stdout_line(line)
    ]
    harness = [e for e in events if getattr(e, "kind", None) is ErrorKind.HARNESS]
    assert harness and "sandbox_required_unavailable" in harness[0].message
    assert ck._names_the_broken_file(harness[0].message)  # the canary counts this refusal
    stderr = (CLAUDE / "claude-settings-canary.stderr.txt").read_text(encoding="utf-8")
    assert "failed validation" in stderr and "permissions.ask" in stderr


@pytest.mark.parametrize("cid", CLAUDE_IDS)
def test_recorded_stderr_forced_mode_only_with_the_mode_flag(cid):
    """2.1.337 wrote the forced-mode warning only for launches with --permission-mode
    (R0 then); today's launches pass none."""
    errors = cl.ClaudeAdapter().parse_stderr((CLAUDE / f"{cid}.stderr.txt").read_text(encoding="utf-8"))
    forced = [e for e in errors if cl.MODE_FORCED_RE.search(e.message)]
    argv = _meta(cid)["argv"]
    assert bool(forced) is ("--permission-mode" in argv)
    for e in forced:
        assert e.kind is ErrorKind.HARNESS and "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB" in e.message
        assert argv[argv.index("--permission-mode") + 1] == "plan"


# ------------------------------------------------------------- redaction of that run


def test_write_recording_replaces_the_messaging_socket_path(tmp_path):
    sock = "/tmp/cc-socks/48213.sock"
    init = {"type": "system", "subtype": "init", "messaging_socket_path": sock, "socketPath": sock + "2"}
    files = ck.write_recording(
        tmp_path,
        "c",
        stdout_lines=[json.dumps(init)],
        stderr_text=f"listening on {sock}\n",
        meta={"argv": ["-p"]},
    )
    text = "".join(p.read_text() for p in files)
    assert "cc-socks" not in text and ".sock" not in text
    assert json.loads((tmp_path / "c.jsonl").read_text())["messaging_socket_path"] == "<socket-1>"
    assert (tmp_path / "c.stderr.txt").read_text() == "listening on <socket-1>\n"


# ------------------------------------------------------------- account-limit metadata

#: A Claude rate limit event and an agy usage answer as the CLIs print them (made-up values).
_RATE_LIMIT_EVENT = {
    "type": "rate_limit_event",
    "rate_limit_info": {
        "status": "allowed_warning",
        "resetsAt": 1797188400,
        "rateLimitType": "seven_day",
        "utilization": 0.81,
        "overageStatus": "rejected",
        "overageDisabledReason": "org_level_disabled",
        "isUsingOverage": True,
        "overageResetsAt": 1797188400000,
        "unifiedWindows": {"seven_day": {"utilization": 0.81, "resetsAt": 1797188400, "status": "allowed"}},
        "newField": "something",
    },
    "uuid": "<uuid-1>",
    "session_id": "<session-1>",
}
_USAGE = {
    "conversation_id": "",
    "status": "SUCCESS",
    "response": "G\tWeekly Limit Remaining\t97%\t2026-12-14T03:27:44Z\n",
    "command": {
        "name": "usage",
        "data": {
            "description": "Within each group, models share a weekly limit and a 5-hour limit.",
            "groups": [
                {
                    "name": "G",
                    "description": "Models within this group: Model A",
                    "buckets": [
                        {
                            "id": "<id-1>",
                            "name": "Weekly Limit Remaining",
                            "description": "it will fully refresh in 6 days, 19 hours.",
                            "window": "weekly",
                            "remaining_fraction": 0.97,
                            "reset_time": "2026-12-14T03:27:44Z",
                        },
                        {
                            "id": "<id-2>",
                            "window": "5h",
                            "remaining_fraction": 1,
                            "reset_time": "1970-01-01T00:00:00Z",
                        },
                    ],
                }
            ],
        },
    },
}


def test_limit_metadata_is_found_and_replaced_by_typed_placeholders():
    for doc in (_RATE_LIMIT_EVENT, _USAGE):
        red = ck.redact_limits(doc)
        assert red != doc and ck.redact_limits(red) == red  # found, and idempotent
    info = ck.redact_limits(_RATE_LIMIT_EVENT)["rate_limit_info"]
    assert info == {
        "status": "allowed_warning",
        "resetsAt": ck.LIMIT_RESET_EPOCH,
        "rateLimitType": "seven_day",
        "utilization": ck.LIMIT_FRACTION,
        "overageStatus": ck.LIMIT_TEXT,
        "overageDisabledReason": ck.LIMIT_TEXT,
        "isUsingOverage": False,
        "overageResetsAt": ck.LIMIT_RESET_EPOCH * 1000,
        "unifiedWindows": {
            "seven_day": {
                "utilization": ck.LIMIT_FRACTION,
                "resetsAt": ck.LIMIT_RESET_EPOCH,
                "status": "allowed",
            }
        },
        "newField": ck.LIMIT_TEXT,  # fail closed: a new field there is replaced too
    }
    usage = ck.redact_limits(_USAGE)
    assert usage["response"] == f"G\tWeekly Limit Remaining\t{ck.LIMIT_PERCENT}%\t{ck.LIMIT_RESET_ISO}\n"
    b1, b2 = usage["command"]["data"]["groups"][0]["buckets"]
    assert b1 == {
        "id": "<id-1>",
        "name": "Weekly Limit Remaining",
        "description": ck.LIMIT_TEXT,
        "window": "weekly",
        "remaining_fraction": ck.LIMIT_FRACTION,
        "reset_time": ck.LIMIT_RESET_ISO,
    }
    assert b2["remaining_fraction"] == ck.LIMIT_FRACTION and b2["reset_time"] == ck.LIMIT_RESET_ISO
    # Group names, the model list and the top description stay: orch maps models with them.
    assert usage["command"]["data"]["groups"][0]["description"] == "Models within this group: Model A"
    assert usage["command"]["data"]["description"] == _USAGE["command"]["data"]["description"]


@pytest.mark.parametrize(
    ("text", "kept"),
    [
        ("You've hit your session limit · resets 3:45pm (Area/City)", "resets <time>"),
        ("limit reached, resets Dec 9 at 3pm", "resets <time>"),
        ("it will fully refresh in 6 days, 19 hours.", "refresh in <duration>."),
        ('{"resetsAt": 1797188400, "utilization": 0.81}', f'"resetsAt": {ck.LIMIT_RESET_EPOCH}'),
    ],
)
def test_limit_metadata_in_free_text(text, kept):
    red = ck.redact_limit_text(text)
    assert red != text and kept in red and ck.redact_limit_text(red) == red


def test_write_recording_redacts_limit_metadata_and_keeps_it_parseable(tmp_path):
    files = ck.write_recording(
        tmp_path,
        "c",
        stdout_lines=[json.dumps(_RATE_LIMIT_EVENT), json.dumps(_USAGE)],
        stderr_text="You've hit your weekly limit · resets 3pm (Area/City)\n",
        meta={"argv": ["-p"]},
    )
    text = "".join(p.read_text() for p in files)
    for raw in (
        "1797188400",
        "0.81",
        "0.97",
        "97%",
        "2026-12-14",
        "org_level_disabled",
        "Area/City",
        "19 hours",
    ):
        assert raw not in text, raw
    for path in files:
        test_recording_holds_no_private_values(path)
    lines = (tmp_path / "c.jsonl").read_text().splitlines()
    (event,) = cl.ClaudeAdapter().parse_stdout_line(lines[0])
    assert isinstance(event, RateLimit) and event.window == "seven_day"
    assert event.resets_at == ck.LIMIT_RESET_EPOCH and event.using_overage is False
    groups = agy_mod.parse_usage_groups(lines[1])
    assert agy_mod.quota_left(groups, "model-a") is True


def test_reredact_recordings_in_place(tmp_path):
    rec = tmp_path / "claude"
    rec.mkdir()
    (rec / "c.jsonl").write_text(
        json.dumps({"type": "system", "uuid": "<uuid-2>"}) + "\n" + json.dumps(_RATE_LIMIT_EVENT) + "\n",
        encoding="utf-8",
    )
    (rec / "c.stderr.txt").write_text("limit · resets 3pm (Area/City)\n", encoding="utf-8")
    (rec / "c.meta.json").write_text(json.dumps({"argv": ["-p"]}, indent=2) + "\n", encoding="utf-8")
    (rec / "notes.txt").write_text("resets 3pm\n", encoding="utf-8")  # not a recording file
    before = (rec / "c.jsonl").read_text().splitlines()
    with pytest.raises(AssertionError):
        test_recording_holds_no_private_values(rec / "c.jsonl")
    changed, findings = ck.reredact_recordings([tmp_path])
    assert sorted(p.name for p in changed) == ["c.jsonl", "c.stderr.txt"] and findings == []
    after = (rec / "c.jsonl").read_text().splitlines()
    assert after[0] == before[0]  # untouched lines stay byte for byte; ids are not renumbered
    assert json.loads(after[1])["uuid"] == "<uuid-1>"
    for name in ("c.jsonl", "c.stderr.txt", "c.meta.json"):
        test_recording_holds_no_private_values(rec / name)
    assert (rec / "notes.txt").read_text() == "resets 3pm\n"
    assert ck.reredact_recordings([tmp_path]) == ([], [])  # a second run changes nothing
    with pytest.raises(FileNotFoundError):
        ck.reredact_recordings([tmp_path / "missing"])


# ------------------------------------------------------------- agy account queries


def _usage_groups():
    return agy_mod.parse_usage_groups((AGY / "agy-usage-shape.jsonl").read_text(encoding="utf-8"))


def test_recorded_agy_usage_is_the_shape_orch_reads():
    text = (AGY / "agy-usage-shape.jsonl").read_text(encoding="utf-8")
    assert agy_mod.classify_usage_run(0, text, "") == ("ok", "")
    meta = json.loads((AGY / "agy-usage-shape.meta.json").read_text(encoding="utf-8"))
    assert meta["argv"] == list(agy_mod.AgyAdapter.usage_argv("agy")[1:]) and meta["exit_code"] == 0
    groups = _usage_groups()
    assert len(groups) == 2 and all(g.name for g in groups)
    assert [len(g.models) for g in groups] == [6, 2]
    for g in groups:
        assert sorted(b.window for b in g.buckets) == ["five_hour", "weekly"]
        for b in g.buckets:
            assert b.remaining == ck.LIMIT_FRACTION and b.resets_at == ck.LIMIT_RESET_EPOCH  # redacted
            assert {"id", "name", "window", "remaining_fraction", "reset_time"} <= set(b.raw)
            assert b.raw["window"] in ("weekly", "5h")


def test_recorded_agy_models_each_map_to_one_quota_group():
    """Every model ``agy models`` listed maps to exactly one group of the same day's
    ``agy usage`` by its display name; by id alone only those whose id spells it."""
    text = (AGY / "agy-models.jsonl").read_text(encoding="utf-8")
    catalog = agy_mod.parse_models(text)
    assert len(catalog) == len([ln for ln in text.splitlines() if ln.strip()]) == 20
    groups = _usage_groups()
    by_group = {g.name: 0 for g in groups}
    unmapped_by_id = []
    for model, label in catalog.items():
        group = agy_mod.group_for_model(groups, model, catalog)
        assert group is not None, (model, label)
        by_group[group.name] += 1
        assert agy_mod.headroom(groups, model, catalog).left is True  # placeholders: some left
        if agy_mod.group_for_model(groups, model) is None:
            unmapped_by_id.append(label)
    assert sorted(by_group.values()) == [6, 14]
    assert len(unmapped_by_id) == 3 and all(label.startswith("Orchestrator") for label in unmapped_by_id)
    stderr = (AGY / "agy-models.stderr.txt").read_text(encoding="utf-8")
    assert agy_mod.parse_models(stderr) == {}  # its progress line is not a model


def test_recorded_agy_answers_through_the_manager_probe_and_the_setup_check(tmp_path, monkeypatch):
    """The recorded ``agy usage`` and ``agy models`` answers, replayed through the two
    places that run them: the manager's probe (login and DN-12 quota) and the setup
    guide's login check."""
    import subprocess

    from orch.adapters import detect
    from orch.cli.setup import AgyLoginCheck, check_agy_login
    from orch.manager.__main__ import AgyLoginProbe

    usage = (AGY / "agy-usage-shape.jsonl").read_text(encoding="utf-8")
    models = (AGY / "agy-models.jsonl").read_text(encoding="utf-8")
    models_err = (AGY / "agy-models.stderr.txt").read_text(encoding="utf-8")
    seen: list[str] = []

    def run(argv, **kw):
        seen.append(argv[1])
        out, err = (models, models_err) if argv[1] == "models" else (usage, "")
        return subprocess.CompletedProcess(argv, 0, out.encode(), err.encode())

    home = tmp_path / "agy-homes" / "1"
    home.mkdir(parents=True)
    probe = AgyLoginProbe(
        lambda h: "/orch-test/bin/agy", homes=(home,), run=run, environ={"HOME": "/elsewhere"}
    )
    assert probe().state == "ok"
    for model, label in agy_mod.parse_models(models).items():
        seen.clear()
        assert probe.quota_left(model) is True, (model, label)  # placeholders: some left
        assert seen == (["usage", "models"] if label.startswith("Orchestrator") else ["usage"]), model
    seen.clear()
    assert probe.quota_left("not-a-listed-model") is None and seen == ["usage", "models"]
    monkeypatch.setattr(detect, "resolve_exe", lambda harness, env_path=None: ("/orch-test/bin/agy", None))
    assert check_agy_login(run, environ={"PATH": "/usr/bin"}, home=home) == AgyLoginCheck("ok")
