"""orch MCP server: exact commander tool set and stdio protocol (DESIGN §14 P0, §16.2, §16.8)."""

from __future__ import annotations

import io
import json
import os
import re
import select
import stat
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from orch.mcp.server import (
    INVALID_PARAMS,
    INVALID_REQUEST,
    LATEST_PROTOCOL_VERSION,
    MAX_JSON_DEPTH,
    METHOD_NOT_FOUND,
    PARSE_ERROR,
    STUB_MESSAGE,
    Server,
    serve,
    server_config,
)
from orch.mcp.tools import (
    ACTION_COMMON_FIELDS,
    ORCH_ACTION_TOOLS,
    ORCH_VIEW_TOOLS,
    TOOL_SPECS,
    full_tool_names,
    mcp_tool_list,
)

SRC = Path(__file__).resolve().parents[1] / "src"

# Copied by hand from DESIGN §16.2 so this test does not trust tools.py.
DESIGN_VIEW = (
    "status list_attempts get_attempt tail_attempt get_diff get_card get_lineage get_events "
    "get_capacity get_offerings get_ledger read_file grep_repo get_inbox search_decisions"
).split()
DESIGN_ACTION = (
    "kill_attempt reassign_card split_card replan_card request_plan set_priority pause_lane "
    "resume_lane prefer_offering drain_host request_extra_check annotate_card notify_human "
    "inbox_reply log_decision ack_events request_rotation snooze act undo"
).split()

# Built-in tools the commander must never have (§14 P0, §16.8).
FORBIDDEN = {"Bash", "Write", "Edit", "Read", "WebFetch", "WebSearch", "Agent", "SendMessage", "Monitor"}

# agy injects these parameters into MCP tool calls (agy changelog); a tool must not declare them.
AGY_RESERVED_PARAMS = {"explanation", "toolSummary", "toolAction", "waitForPreviousTools"}

INIT = {
    "jsonrpc": "2.0",
    "id": 0,
    "method": "initialize",
    "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "test-client", "version": "1.0"},
    },
}
INITIALIZED = {"jsonrpc": "2.0", "method": "notifications/initialized"}


def req(req_id: Any, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
    msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
    if params is not None:
        msg["params"] = params
    return msg


def line(msg: Any) -> bytes:
    return msg if isinstance(msg, bytes) else json.dumps(msg).encode() + b"\n"


def _env() -> dict[str, str]:
    return {"PYTHONPATH": str(SRC), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}


def run_server(
    cwd: Path, messages: list[Any], *args: str
) -> tuple[list[dict[str, Any]], subprocess.CompletedProcess]:
    """Send all lines, close stdin, and collect every response. Fails if the server hangs."""
    proc = subprocess.run(
        [sys.executable, "-m", "orch.mcp.server", *args],
        input=b"".join(line(m) for m in messages),
        capture_output=True,
        env=_env(),
        cwd=cwd,
        timeout=10,
        check=False,
    )
    out = [json.loads(raw) for raw in proc.stdout.splitlines()]
    return out, proc


def by_id(responses: list[dict[str, Any]]) -> dict[Any, dict[str, Any]]:
    return {r["id"]: r for r in responses if r.get("id") is not None}


# -- catalog -------------------------------------------------------------------


def test_tool_names_match_design():
    assert list(ORCH_VIEW_TOOLS) == DESIGN_VIEW
    assert list(ORCH_ACTION_TOOLS) == DESIGN_ACTION
    assert list(TOOL_SPECS) == DESIGN_VIEW + DESIGN_ACTION
    assert len(set(TOOL_SPECS)) == 35


def test_full_tool_names():
    names = full_tool_names()
    assert names == {f"mcp__orch__{n}" for n in DESIGN_VIEW + DESIGN_ACTION}
    assert not names & FORBIDDEN
    assert not {n.removeprefix("mcp__orch__") for n in names} & FORBIDDEN
    assert full_tool_names("mcp_orch_") == {f"mcp_orch_{n}" for n in DESIGN_VIEW + DESIGN_ACTION}


def test_tool_schemas():
    tools = mcp_tool_list()
    assert json.loads(json.dumps(tools)) == tools
    for tool in tools:
        name = tool["name"]
        assert re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", "mcp__orch__" + name)  # Anthropic API name limit
        assert 0 < len(tool["description"]) <= 300
        schema = tool["inputSchema"]
        assert schema["type"] == "object"
        props = schema["properties"]
        assert set(schema.get("required", ())) <= set(props)
        assert not set(props) & AGY_RESERVED_PARAMS
        is_action = name in DESIGN_ACTION
        assert tool["annotations"]["readOnlyHint"] is (not is_action)
        if is_action:
            assert set(ACTION_COMMON_FIELDS) <= set(props)
            assert {"reason_code", "evidence_event_ids", "idempotency_key"} <= set(schema["required"])
            assert props["dry_run"]["type"] == "boolean"
        else:
            assert not set(ACTION_COMMON_FIELDS) & set(props)
    act_items = TOOL_SPECS["act"].input_schema["properties"]["actions"]["items"]
    assert set(act_items["properties"]["tool"]["enum"]) == set(DESIGN_ACTION) - {"act"}
    assert TOOL_SPECS["annotate_card"].input_schema["properties"]["note"]["maxLength"] == 1500


# -- stdio, real subprocess --------------------------------------------------------


def test_stdio_session(tmp_path: Path):
    out, proc = run_server(
        tmp_path,
        [
            INIT,
            INITIALIZED,
            req(1, "tools/list"),
            req(2, "tools/call", {"name": "status", "arguments": {}}),
            req(3, "tools/call", {"name": "Bash", "arguments": {"command": "id"}}),
            b"{not json\n",
            req(4, "ping"),
            req(5, "resources/list"),
            {"jsonrpc": "2.0", "method": "notifications/unknown"},
            req("s6", "tools/call", {"name": "kill_attempt"}),
        ],
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stderr == b""
    assert all(r["jsonrpc"] == "2.0" for r in out)
    assert len(out) == 8  # two notifications got no response
    got = by_id(out)

    init = got[0]["result"]
    assert init["protocolVersion"] == "2025-06-18"
    assert init["capabilities"] == {"tools": {}}
    assert init["serverInfo"]["name"] == "orch"

    names = [t["name"] for t in got[1]["result"]["tools"]]
    assert names == DESIGN_VIEW + DESIGN_ACTION
    assert "nextCursor" not in got[1]["result"]

    stub = got[2]["result"]
    assert stub["isError"] is True
    assert stub["content"] == [{"type": "text", "text": STUB_MESSAGE}]

    assert "result" not in got[3]
    assert got[3]["error"]["code"] == INVALID_PARAMS
    assert "Unknown tool: Bash" in got[3]["error"]["message"]

    parse = [r for r in out if r["id"] is None]
    assert len(parse) == 1 and parse[0]["error"]["code"] == PARSE_ERROR

    assert got[4]["result"] == {}
    assert got[5]["error"]["code"] == METHOD_NOT_FOUND
    assert got["s6"]["result"]["isError"] is True  # arguments are optional
    assert [r["id"] for r in out] == [0, 1, 2, 3, None, 4, 5, "s6"]  # in order


def test_exits_on_eof_without_input(tmp_path: Path):
    out, proc = run_server(tmp_path, [])
    assert proc.returncode == 0
    assert out == [] and proc.stderr == b""


def test_answers_before_eof_and_exits_on_close(tmp_path: Path):
    """Each response is flushed at once, and closing stdin ends a live server."""
    proc = subprocess.Popen(
        [sys.executable, "-m", "orch.mcp.server"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=_env(),
        cwd=tmp_path,
    )
    assert proc.stdin is not None and proc.stdout is not None
    try:
        for msg_id, msg in ((0, INIT), (1, req(1, "tools/list"))):
            proc.stdin.write(line(msg))
            proc.stdin.flush()
            ready, _, _ = select.select([proc.stdout], [], [], 5)
            assert ready, "no response within 5 s"
            assert json.loads(proc.stdout.readline())["id"] == msg_id
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        proc.stdout.close()
        assert proc.stderr is not None
        proc.stderr.close()


def test_record_file(tmp_path: Path):
    record = tmp_path / "calls.jsonl"
    record.write_text('{"old":true}\n')
    record.chmod(0o644)
    out, proc = run_server(
        tmp_path,
        [
            INIT,
            INITIALIZED,
            req(1, "tools/list"),
            req(2, "tools/call", {"name": "get_card", "arguments": {"card_id": "C00123"}}),
            req(3, "tools/call", {"name": "WebFetch", "arguments": {"url": "https://example.invalid"}}),
            b"[broken\n",
        ],
        "--record",
        str(record),
    )
    assert proc.returncode == 0, proc.stderr
    assert len(out) == 5
    assert stat.S_IMODE(record.stat().st_mode) == 0o600
    entries = [json.loads(x) for x in record.read_text().splitlines()]
    assert entries[0] == {"old": True}  # appended, not truncated
    assert all("ts" in e for e in entries[1:])
    assert [e.get("method") for e in entries[1:]] == [
        "initialize",
        "notifications/initialized",
        "tools/list",
        "tools/call",
        "tools/call",
        None,
    ]
    assert entries[1]["params"]["clientInfo"]["name"] == "test-client"
    calls = [e for e in entries if e.get("method") == "tools/call"]
    assert [c["tool"] for c in calls] == ["get_card", "WebFetch"]
    assert calls[0]["params"]["arguments"] == {"card_id": "C00123"}
    assert entries[-1]["error"] == "parse_error"


def test_record_survives_unencodable_params(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    # Params nested just under json.loads' depth limit overflow json.dumps in the recorder.
    import orch.mcp.server as server_mod

    real_encode = server_mod._encode

    def encode(obj):
        if "params" in obj:
            raise RecursionError("maximum recursion depth exceeded")
        return real_encode(obj)

    monkeypatch.setattr(server_mod, "_encode", encode)
    record = tmp_path / "calls.jsonl"
    recorder = server_mod.Recorder(record)
    stdin = io.BytesIO(line(INIT) + line(req(2, "tools/call", {"name": "get_card", "arguments": {}})))
    stdout = io.BytesIO()
    try:
        assert serve(stdin, stdout, recorder=recorder) == 0
    finally:
        recorder.close()
    replies = [json.loads(x) for x in stdout.getvalue().splitlines()]
    assert [r["id"] for r in replies] == [0, 2]
    entries = [json.loads(x) for x in record.read_text().splitlines()]
    assert [(e["method"], e.get("id"), e["error"]) for e in entries] == [
        ("initialize", 0, "unencodable_params"),
        ("tools/call", 2, "unencodable_params"),
    ]


def test_record_file_new_is_private(tmp_path: Path):
    record = tmp_path / "new.jsonl"
    _, proc = run_server(tmp_path, [], "--record", str(record))
    assert proc.returncode == 0
    assert record.exists() and stat.S_IMODE(record.stat().st_mode) == 0o600


def test_record_refuses_symlink(tmp_path: Path):
    target = tmp_path / "target"
    target.write_text("")
    link = tmp_path / "link.jsonl"
    link.symlink_to(target)
    _, proc = run_server(tmp_path, [INIT], "--record", str(link))
    assert proc.returncode == 2
    assert b"cannot open record file" in proc.stderr
    assert proc.stdout == b""
    assert target.read_text() == ""


def test_server_config_runs(tmp_path: Path):
    record = tmp_path / "rec.jsonl"
    cfg = server_config(record=record)
    assert cfg["args"][-2:] == ["--record", str(record)]
    proc = subprocess.run(
        [cfg["command"], *cfg["args"]],
        input=line(INIT) + line(req(1, "tools/list")),
        capture_output=True,
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), **cfg["env"]},
        cwd=tmp_path,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    responses = [json.loads(x) for x in proc.stdout.splitlines()]
    assert len(responses[1]["result"]["tools"]) == 35
    assert record.exists()


# -- protocol details, in process -------------------------------------------------


def run_inproc(raw: bytes, max_line_bytes: int = 1024) -> list[dict[str, Any]]:
    out = io.BytesIO()
    assert serve(io.BytesIO(raw), out, max_line_bytes=max_line_bytes) == 0
    return [json.loads(x) for x in out.getvalue().splitlines()]


@pytest.mark.parametrize(
    ("requested", "expected"),
    [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2024-11-05", "2024-11-05"),
        ("2026-07-28", LATEST_PROTOCOL_VERSION),
        ("1999-01-01", LATEST_PROTOCOL_VERSION),
        (None, LATEST_PROTOCOL_VERSION),
        (["2025-06-18"], LATEST_PROTOCOL_VERSION),
    ],
)
def test_version_negotiation(requested, expected):
    params = {"capabilities": {}, "clientInfo": {"name": "c", "version": "0"}}
    if requested is not None:
        params["protocolVersion"] = requested
    server = Server()
    resp = server.handle_message(req(1, "initialize", params))
    assert resp is not None
    assert resp["result"]["protocolVersion"] == expected
    assert server.protocol_version == expected


@pytest.mark.parametrize(
    ("msg", "resp_id"),
    [
        ([req(1, "ping")], None),  # batches dropped in MCP 2025-06-18
        ([], None),
        ("ping", None),
        (42, None),
        ({"id": 1, "method": "ping"}, 1),  # no jsonrpc
        ({"jsonrpc": "1.0", "id": 2, "method": "ping"}, 2),
        ({"jsonrpc": "2.0", "id": 3, "method": 7}, 3),
        ({"jsonrpc": "2.0", "id": None, "method": "ping"}, None),
        ({"jsonrpc": "2.0", "id": True, "method": "ping"}, None),
        ({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}, None),
        ({"jsonrpc": "2.0", "id": {"x": 1}, "method": "ping"}, None),
        ({"jsonrpc": "2.0", "id": 4}, 4),
    ],
)
def test_invalid_requests(msg, resp_id):
    resp = Server().handle_message(msg)
    assert resp is not None
    assert resp["id"] == resp_id
    assert resp["error"]["code"] == INVALID_REQUEST


@pytest.mark.parametrize(
    "params",
    [
        [1, 2],
        {"arguments": {}},
        {"name": 5},
        {"name": "status", "arguments": "x"},
        {"name": "status", "arguments": [1]},
        {"name": "x" * 10_000},
    ],
)
def test_tools_call_bad_params(params):
    resp = Server().handle_message(req(9, "tools/call", params))
    assert resp is not None
    assert resp["error"]["code"] == INVALID_PARAMS
    assert len(resp["error"]["message"]) < 200


def test_tools_list_rejects_cursor():
    resp = Server().handle_message(req(1, "tools/list", {"cursor": "abc"}))
    assert resp is not None and resp["error"]["code"] == INVALID_PARAMS


def test_notifications_and_responses_get_no_reply():
    server = Server()
    assert server.handle_message(INITIALIZED) is None
    assert server.client_initialized
    assert server.handle_message({"jsonrpc": "2.0", "method": "notifications/cancelled"}) is None
    assert server.handle_message({"jsonrpc": "2.0", "method": "whatever"}) is None
    assert server.handle_message({"jsonrpc": "2.0", "id": 7, "result": {}}) is None
    assert server.handle_message({"jsonrpc": "2.0", "id": 8, "error": {"code": 1, "message": "x"}}) is None


@pytest.mark.parametrize(
    "raw",
    [
        b"{",
        b"\xff\xfe{}",  # not UTF-8
        b'{"jsonrpc":"2.0","id":1,"method":"ping","params":{"x":NaN}}',
        b"[" * 100_000 + b"]" * 100_000,  # too deep
    ],
)
def test_parse_errors(raw):
    resp = Server().handle_line(raw)
    assert resp is not None
    assert resp == {"jsonrpc": "2.0", "id": None, "error": {"code": PARSE_ERROR, "message": "Parse error"}}


def test_nesting_limit_is_the_same_on_every_python():
    """Python 3.15 parses JSON nested 100k deep; the server still refuses it, at a fixed depth."""
    at = Server().handle_line(b"[" * MAX_JSON_DEPTH + b"]" * MAX_JSON_DEPTH)
    assert at is not None and at["error"]["code"] == INVALID_REQUEST  # parsed: a (refused) batch
    over = Server().handle_line(b"[" * (MAX_JSON_DEPTH + 1) + b"]" * (MAX_JSON_DEPTH + 1))
    assert over is not None and over["error"] == {"code": PARSE_ERROR, "message": "Parse error"}
    deep_params = b'{"jsonrpc":"2.0","id":1,"method":"ping","params":' + b'{"a":' * 600 + b"1" + b"}" * 601
    resp = Server().handle_line(deep_params)
    assert resp is not None and resp["error"]["code"] == PARSE_ERROR


def test_stream_edge_cases():
    raw = (
        b"\n   \r\n"  # blank lines are skipped
        + b'{"jsonrpc":"2.0","id":1,"method":"ping"}\r\n'  # CRLF
        + b'{"jsonrpc":"2.0","id":"'
        + b"a" * 2000
        + b'","method":"ping"}\n'  # too long
        + b'{"jsonrpc":"2.0","id":2,"method":"ping"}'  # last line without newline
    )
    out = run_inproc(raw, max_line_bytes=1024)
    assert [r["id"] for r in out] == [1, None, 2]
    assert out[1]["error"]["code"] == INVALID_REQUEST


def test_output_is_one_ascii_line_per_message():
    raw = line(req("id\nwith newline\udc80", "ping"))
    out = io.BytesIO()
    serve(io.BytesIO(raw), out)
    data = out.getvalue()
    assert data.count(b"\n") == 1 and data.endswith(b"\n")
    assert data.isascii()
    assert json.loads(data)["id"] == "id\nwith newline\udc80"
