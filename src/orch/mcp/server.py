"""Minimal stdio MCP server for the orch commander tools (DESIGN §16.2, §16.8).

P0 stub: it lists exactly the orch tools and answers every ``tools/call`` with
an error result, so the P0 commander lock test can show which tools a
commander sees and which it tries to call (§14 P0). The manager link is P1b.

Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout (MCP stdio). Only
protocol messages go to stdout. The server exits 0 on stdin EOF.

Run: ``python -m orch.mcp.server [--record FILE]``.
"""

from __future__ import annotations

import argparse
import json
import os
import stat
import sys
import time
from collections.abc import Callable, Iterator, Mapping, Sequence
from pathlib import Path
from typing import IO, Any

from orch import __version__
from orch.mcp.tools import SERVER_NAME, TOOL_SPECS, mcp_tool_list

#: Newest first. A client asking for any other version gets the newest
#: (MCP lifecycle, version negotiation); the client decides whether to go on.
#: P0-CONFIRM: the versions Claude Code 2.1.336 and agy 1.5.24 request (agy's
#: binary also names 2026-07-28); read them from a --record file.
SUPPORTED_PROTOCOL_VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
LATEST_PROTOCOL_VERSION = SUPPORTED_PROTOCOL_VERSIONS[0]

STUB_MESSAGE = "orch manager not connected (P0 stub)"

#: Longer lines are dropped with an Invalid Request error instead of being parsed.
MAX_LINE_BYTES = 4 * 1024 * 1024
#: Deeper JSON nesting is a parse error. Python up to 3.14 refused it inside json.loads with
#: RecursionError near depth 1000; 3.15 parses it, so the limit is explicit and the same on
#: every version. MCP messages nest a few levels.
MAX_JSON_DEPTH = 512

PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL_ERROR = -32603

_NAME_CHARS = 100  # longest client-supplied name echoed back in an error message


class _InvalidParams(Exception):
    pass


def _reject_constant(name: str) -> Any:
    raise ValueError(f"not JSON: {name}")


def _too_deep(obj: Any, limit: int = MAX_JSON_DEPTH) -> bool:
    """True when arrays and objects nest deeper than ``limit`` (iterative: no recursion)."""
    stack = [(obj, 1)]
    while stack:
        cur, depth = stack.pop()
        if isinstance(cur, dict):
            children: Any = cur.values()
        elif isinstance(cur, list):
            children = cur
        else:
            continue
        if depth > limit:
            return True
        stack.extend((c, depth + 1) for c in children)
    return False


def _error(req_id: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}}


def _encode(obj: Mapping[str, Any]) -> bytes:
    # ASCII output never contains a raw newline and survives lone surrogates.
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=True).encode("ascii") + b"\n"


class Recorder:
    """Appends one JSON line per received message to a private file (mode 0600).

    Used to prove which tools a commander tried to call (§14 P0). Refuses
    symlinks and non-regular files.
    """

    def __init__(self, path: Path) -> None:
        flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC | os.O_NOFOLLOW
        fd = os.open(path, flags, 0o600)
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise OSError(f"not a regular file: {path}")
            os.fchmod(fd, 0o600)
        except BaseException:
            os.close(fd)
            raise
        self._fd: int | None = fd

    def write(self, entry: Mapping[str, Any]) -> None:
        if self._fd is None:
            raise OSError("record file is closed")
        view = memoryview(_encode({"ts": round(time.time(), 3), **entry}))
        while view:
            view = view[os.write(self._fd, view) :]

    def close(self) -> None:
        if self._fd is not None:
            os.close(self._fd)
            self._fd = None


class Server:
    """Protocol state and dispatch. One instance per stdio connection."""

    def __init__(self, recorder: Recorder | None = None) -> None:
        self.recorder = recorder
        self.protocol_version: str | None = None
        self.client_initialized = False
        self._requests: dict[str, Callable[[dict[str, Any]], dict[str, Any]]] = {
            "initialize": self._initialize,
            "ping": lambda _params: {},
            "tools/list": self._tools_list,
            "tools/call": self._tools_call,
        }

    def handle_line(self, line: bytes) -> dict[str, Any] | None:
        """Handle one raw input line. Returns the response, or None for no response."""
        text = line.strip()
        if not text:
            return None
        try:
            msg = json.loads(text.decode("utf-8"), parse_constant=_reject_constant)
            if _too_deep(msg):
                raise ValueError("nesting too deep")
        except (ValueError, RecursionError):  # bad UTF-8 or JSON, NaN, nesting too deep
            self._record({"error": "parse_error", "size": len(text)})
            return _error(None, PARSE_ERROR, "Parse error")
        return self.handle_message(msg)

    def oversized_line(self, size: int) -> dict[str, Any]:
        self._record({"error": "line_too_long", "size": size})
        return _error(None, INVALID_REQUEST, "Invalid Request: line too long")

    def handle_message(self, msg: Any) -> dict[str, Any] | None:
        if isinstance(msg, list):
            # JSON-RPC batches were dropped from MCP in 2025-06-18.
            self._record({"error": "batch_not_supported"})
            return _error(None, INVALID_REQUEST, "Invalid Request: batches are not supported")
        if not isinstance(msg, dict):
            self._record({"error": "invalid_request"})
            return _error(None, INVALID_REQUEST, "Invalid Request")
        method = msg.get("method")
        if method is None and "id" in msg and ("result" in msg or "error" in msg):
            return None  # a response; this server never sends requests
        has_id = "id" in msg
        req_id = msg.get("id")
        id_ok = isinstance(req_id, str | int) and not isinstance(req_id, bool)  # MCP: no null ids
        if msg.get("jsonrpc") != "2.0" or not isinstance(method, str) or (has_id and not id_ok):
            self._record({"error": "invalid_request"})
            return _error(req_id if id_ok else None, INVALID_REQUEST, "Invalid Request")
        params = msg.get("params")
        self._record_message(method, msg)
        if not has_id:
            if method == "notifications/initialized":
                self.client_initialized = True
            return None  # notifications never get a response; unknown ones are ignored
        if params is not None and not isinstance(params, dict):
            return _error(req_id, INVALID_PARAMS, "Invalid params: params must be an object")
        handler = self._requests.get(method)
        if handler is None:
            return _error(req_id, METHOD_NOT_FOUND, f"Method not found: {method[:_NAME_CHARS]}")
        try:
            result = handler(params or {})
        except _InvalidParams as exc:
            return _error(req_id, INVALID_PARAMS, str(exc))
        except Exception as exc:  # never crash on input (§14 P0 stub)
            print(
                f"orch-mcp: internal error in {method[:_NAME_CHARS]}: {type(exc).__name__}", file=sys.stderr
            )
            return _error(req_id, INTERNAL_ERROR, "Internal error")
        return {"jsonrpc": "2.0", "id": req_id, "result": result}

    # -- requests -----------------------------------------------------------

    def _initialize(self, params: dict[str, Any]) -> dict[str, Any]:
        requested = params.get("protocolVersion")
        version = requested if requested in SUPPORTED_PROTOCOL_VERSIONS else LATEST_PROTOCOL_VERSION
        self.protocol_version = version
        return {
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": __version__},
        }

    def _tools_list(self, params: dict[str, Any]) -> dict[str, Any]:
        if params.get("cursor") is not None:
            raise _InvalidParams("Invalid params: unknown cursor")  # one page, no cursors issued
        return {"tools": mcp_tool_list()}

    def _tools_call(self, params: dict[str, Any]) -> dict[str, Any]:
        name = params.get("name")
        if not isinstance(name, str):
            raise _InvalidParams("Invalid params: name must be a string")
        if name not in TOOL_SPECS:
            raise _InvalidParams(f"Unknown tool: {name[:_NAME_CHARS]}")
        arguments = params.get("arguments")
        if arguments is not None and not isinstance(arguments, dict):
            raise _InvalidParams("Invalid params: arguments must be an object")
        # Tool execution error, not a protocol error: the model sees it (MCP tools spec).
        return {"content": [{"type": "text", "text": STUB_MESSAGE}], "isError": True}

    # -- recording ----------------------------------------------------------

    def _record_message(self, method: str, msg: dict[str, Any]) -> None:
        if self.recorder is None:
            return
        entry: dict[str, Any] = {"method": method}
        if "id" in msg:
            entry["id"] = msg["id"]
        params = msg.get("params")
        if params is not None:
            entry["params"] = params
        if method == "tools/call" and isinstance(params, dict):
            entry["tool"] = params.get("name")
        try:
            self.recorder.write(entry)
        except (RecursionError, ValueError):  # nested too deep for json.dumps; never crash on input
            req_id = entry.get("id")
            placeholder: dict[str, Any] = {"method": method, "error": "unencodable_params"}
            if isinstance(req_id, (str, int)) and not isinstance(req_id, bool):
                placeholder["id"] = req_id
            self.recorder.write(placeholder)

    def _record(self, entry: Mapping[str, Any]) -> None:
        if self.recorder is not None:
            self.recorder.write(entry)


def _read_lines(stream: IO[bytes], max_bytes: int) -> Iterator[bytes | int]:
    """Yield input lines, or the size of a line longer than ``max_bytes``."""
    while True:
        line = stream.readline(max_bytes + 1)
        if not line:
            return
        if len(line) > max_bytes and not line.endswith(b"\n"):
            size = len(line)
            while True:  # drop the rest of the oversized line
                more = stream.readline(max_bytes + 1)
                size += len(more)
                if not more or more.endswith(b"\n"):
                    break
            yield size
            continue
        yield line


def serve(
    stdin: IO[bytes],
    stdout: IO[bytes],
    *,
    recorder: Recorder | None = None,
    max_line_bytes: int = MAX_LINE_BYTES,
) -> int:
    """Serve one connection until stdin EOF. Returns the exit code."""
    server = Server(recorder)
    for item in _read_lines(stdin, max_line_bytes):
        response = server.oversized_line(item) if isinstance(item, int) else server.handle_line(item)
        if response is not None:
            stdout.write(_encode(response))
            stdout.flush()
    return 0


def server_config(*, python: str | None = None, record: Path | None = None) -> dict[str, Any]:
    """Stdio server entry for an MCP config ``{"mcpServers": {"orch": ...}}`` (§16.8).

    ``-P`` keeps the working directory off ``sys.path``; ``PYTHONPATH`` points
    at this package because the commander environment is allowlisted (§7.2).
    """
    args = ["-P", "-s", "-m", "orch.mcp.server"]
    if record is not None:
        args += ["--record", str(record)]
    src_dir = Path(__file__).resolve().parents[2]
    return {"command": python or sys.executable, "args": args, "env": {"PYTHONPATH": str(src_dir)}}


def _silence_stdout() -> None:
    # The client went away; stop Python from failing again when it flushes at exit.
    devnull = os.open(os.devnull, os.O_WRONLY)
    os.dup2(devnull, sys.stdout.fileno())
    os.close(devnull)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="python -m orch.mcp.server",
        description="orch commander MCP server over stdio (P0 stub, DESIGN §16.2).",
    )
    parser.add_argument(
        "--record",
        type=Path,
        metavar="FILE",
        help="append every received message as one JSON line to FILE (mode 0600)",
    )
    args = parser.parse_args(argv)
    recorder = None
    if args.record is not None:
        try:
            recorder = Recorder(args.record)
        except OSError as exc:
            print(f"orch-mcp: cannot open record file {args.record}: {exc}", file=sys.stderr)
            return 2
    try:
        return serve(sys.stdin.buffer, sys.stdout.buffer, recorder=recorder)
    except BrokenPipeError:
        _silence_stdout()
        return 0
    except KeyboardInterrupt:
        return 130
    except OSError as exc:  # record write failed: stop loudly rather than lose evidence
        print(f"orch-mcp: {exc}", file=sys.stderr)
        return 1
    finally:
        if recorder is not None:
            recorder.close()


if __name__ == "__main__":
    raise SystemExit(main())
