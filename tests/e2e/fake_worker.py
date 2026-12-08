"""Fake ``claude`` / ``agy`` for the e2e suite (DESIGN §14 P1a). Test-only, standard library only.

Run as ``python -I -S fake_worker.py <harness> <state dir> <cli argv...>`` by the
launchers that ``harness.E2EWorld`` writes to ``<root>/bin``. It never contacts a
model. It builds the stream-json a real CLI would print from the P0 samples in
``tests/fixtures/{claude,agy}`` with the launch's own values patched in (cwd, the
``--model`` value, the ``--tools`` list, the permission mode), then execs
``tests/fakes/fake_cli.py`` to replay it with real signal behaviour.

Role: an R0 judge (claude ``--tools Read,Glob,Grep``, agy without ``--mode``: its Default
mode comes from ``--settings``, agy 1.5.25) reads ``judge.json``; any other launch is an
R1 worker and reads ``behave.json``.

``behave.json``: ``{card_id | "*": [behaviour per attempt, ...]}`` (the last repeats):

- ``"done"`` / ``{"do": "done", "files": {path: text}, "links": {path: target},
  "delete": [path]}``: changes the worktree, ends with ``status: done``.
- ``"nochange"``: ends done without changing anything. ``"blocked"``: ``status: blocked``.
- ``{"do": "quota", "reset": epoch}``: the Claude rate-limit rejection sample, exit 1.
- ``{"do": "sleep", "s": N}``: init, then waits; ends its turn on SIGINT like a CLI.
- ``{"do": "hang", "s": N}``: init, then waits ignoring SIGINT and SIGTERM, with a
  sleeping grandchild in the same process group (only SIGKILL ends them).

``judge.json``: ``{title substring: [entry, ...]}`` (the last repeats; no match: PASS).
An entry is ``"PASS"``, ``"FAIL"`` or ``{"verdict": {...}, "tool": name, "read": path}``:
``tool`` replaces the read tool of the run, ``read`` is the path it reads (default: a
file inside the snapshot).

Files written under the state dir (read by the harness):

- ``env/<harness>-<pid>.json``: this process's whole environment, first thing (§6.3).
- ``procs.jsonl``: one line per start (pid, pgid, harness, role, card, attempt, child pid).
- ``judges.jsonl``: one line per judge run (harness, model, cwd, title, verdict, tool, read).
- ``counts/<card>`` and ``counts/<card>.<harness>``: one byte per attempt.
- ``streams/<pid>.jsonl``: the stream handed to fake_cli.py.

P0-CONFIRM: the samples are the synthetic P0 fixtures, not live recordings; event
shapes, the agy init ``model`` field and the agy tool names (``view_file``) are only as
right as those fixtures until a live P0 run records them.
"""

from __future__ import annotations

import copy
import hashlib
import json
import os
import re
import signal
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TESTS = os.path.dirname(HERE)
FIXTURES = os.path.join(TESTS, "fixtures")
FAKE_CLI = os.path.join(TESTS, "fakes", "fake_cli.py")

CLAUDE_R1 = "claude/synthetic_r1_normal.jsonl"
CLAUDE_R0 = "claude/synthetic_r0_structured.jsonl"
CLAUDE_QUOTA = "claude/synthetic_rate_limit_rejected.jsonl"
AGY_R1 = "agy/synthetic_r1_normal.jsonl"
AGY_R0 = "agy/synthetic_r0_plan_structured.jsonl"
#: Directory names the samples use for the worker's cwd.
SAMPLE_DIRS = (
    "/orch-test/attempt-1/work",
    "/orch-test/attempt-2/snapshot",
    "/synthetic/workdir",
    "/synthetic/snapshot",
)

CLAIMS = {"done": "did it", "remaining": "", "caution": "", "ruled_out": []}
DONE = {"status": "done", "claims": CLAIMS}
BLOCKED = {"status": "blocked", "blocked_reason": "missing_env", "claims": CLAIMS}
VERDICTS = {
    "PASS": {"verdict": "PASS", "findings": [], "repro_tests": []},
    "FAIL": {
        "verdict": "FAIL",
        "findings": [{"text": "wrong result", "severity": "high"}],
        "repro_tests": [],
    },
}


def load(rel: str) -> list[dict]:
    with open(os.path.join(FIXTURES, rel), encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


def flag(args: list[str], name: str) -> str | None:
    try:
        return args[args.index(name) + 1]
    except (ValueError, IndexError):
        return None


def append_line(path: str, obj: object) -> None:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8"))
    finally:
        os.close(fd)


def write_json(path: str, obj: object) -> None:
    with open(path, "w", encoding="utf-8") as f:
        json.dump(obj, f, ensure_ascii=False)


def repath(obj: object, cwd: str) -> object:
    """Replace the samples' worker directories with the real cwd in every string."""
    if isinstance(obj, str):
        for d in SAMPLE_DIRS:
            obj = obj.replace(d, cwd)
        return obj
    if isinstance(obj, list):
        return [repath(v, cwd) for v in obj]
    if isinstance(obj, dict):
        return {k: repath(v, cwd) for k, v in obj.items()}
    return obj


def pick(plan: list, n: int) -> object:
    return plan[min(n, len(plan)) - 1]


def first_file(root: str) -> str:
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        for name in sorted(filenames):
            return os.path.join(dirpath, name)
    return os.path.join(root, "README.md")


# --------------------------------------------------------------------------- claude


def claude_mode(args: list[str]) -> str | None:
    """``--permission-mode``, else ``permissions.defaultMode`` of the ``--settings`` file."""
    mode = flag(args, "--permission-mode")
    if mode:
        return mode
    path = flag(args, "--settings")
    try:
        with open(path or "", encoding="utf-8") as f:
            return json.load(f).get("permissions", {}).get("defaultMode")
    except (OSError, ValueError, AttributeError):
        return None


def claude_init(sample: dict, args: list[str], cwd: str, model: str) -> dict:
    init = copy.deepcopy(sample)
    tools = [t for t in (flag(args, "--tools") or "").split(",") if t]
    if "--json-schema" in args:
        tools.append("StructuredOutput")
    init.update(cwd=cwd, model=model, tools=tools, permissionMode=claude_mode(args))
    return init


def claude_usage(result: dict, model: str) -> dict:
    """The sample's modelUsage with its first (main) model renamed to the routed one."""
    usage = result.get("modelUsage") or {}
    out = {}
    for i, (name, value) in enumerate(usage.items()):
        out[model if i == 0 else name] = value
    return out


def claude_build(args: list[str], cwd: str, model: str, status: dict) -> list[dict]:
    lines = [repath(line, cwd) for line in load(CLAUDE_R1)]
    lines[0] = claude_init(lines[0], args, cwd, model)
    result = lines[-1]
    result["modelUsage"] = claude_usage(result, model)
    result["structured_output"] = status
    return lines


def claude_quota(args: list[str], cwd: str, model: str, reset: float) -> list[dict]:
    lines = [repath(line, cwd) for line in load(CLAUDE_QUOTA)]
    lines[0] = claude_init(lines[0], args, cwd, model)
    for line in lines:
        if line.get("type") == "rate_limit_event":
            line["rate_limit_info"]["resetsAt"] = int(reset)
    return lines


def claude_judge(args: list[str], cwd: str, model: str, verdict: dict, tool: str, read: str) -> list[dict]:
    init, answer, answered, result = load(CLAUDE_R0)
    lines = [claude_init(init, args, cwd, model)]
    lines.append(
        {
            "type": "assistant",
            "session_id": init.get("session_id"),
            "message": {
                "role": "assistant",
                "model": model,
                "content": [
                    {"type": "tool_use", "id": "toolu_read", "name": tool, "input": {"file_path": read}}
                ],
            },
            "parent_tool_use_id": None,
        }
    )
    lines.append(
        {
            "type": "user",
            "session_id": init.get("session_id"),
            "parent_tool_use_id": None,
            "message": {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_read", "content": "x", "is_error": False}
                ],
            },
        }
    )
    answer["message"]["model"] = model
    answer["message"]["content"][0]["input"] = verdict
    lines += [answer, answered]
    result["modelUsage"] = claude_usage(result, model)
    result["structured_output"] = verdict
    lines.append(result)
    return lines


# --------------------------------------------------------------------------- agy


def agy_init(sample: dict, args: list[str], cwd: str, model: str) -> dict:
    init = copy.deepcopy(sample)
    # agy reports "request-review" for a launch without --mode (recorded, 1.5.25).
    init.update(cwd=cwd, model=model, permission_mode=flag(args, "--mode") or "request-review")
    return init


def agy_build(args: list[str], cwd: str, model: str, status: dict) -> list[dict]:
    lines = [repath(line, cwd) for line in load(AGY_R1)]
    lines[0] = agy_init(lines[0], args, cwd, model)
    lines[-1]["structured_output"] = status
    return lines


def agy_judge(args: list[str], cwd: str, model: str, verdict: dict, tool: str, read: str) -> list[dict]:
    init, step, said, result = load(AGY_R0)
    step = copy.deepcopy(step)
    step["tool_info"] = {"name": tool, "parameters": {"AbsolutePath": read}, "output": "x"}
    result["structured_output"] = verdict
    result["response"] = json.dumps(verdict)
    return [agy_init(init, args, cwd, model), step, said, result]


# --------------------------------------------------------------------------- roles


def is_judge(harness: str, args: list[str]) -> bool:
    if harness == "claude":
        # claude R0 starts in "default" like every role (claude.PERMISSION_MODE): its
        # read-only tool list marks it.
        return flag(args, "--tools") == "Read,Glob,Grep"
    return "--mode" not in args


def prompt_of(harness: str, args: list[str]) -> str:
    if harness == "claude":
        return " ".join(args[args.index("--") + 1 :]) if "--" in args else ""
    return flag(args, "-p") or ""


def count(state: str, name: str) -> int:
    path = os.path.join(state, "counts", name)
    with open(path, "a", encoding="utf-8") as f:
        f.write("x")
    return os.path.getsize(path)


def judge(harness: str, args: list[str], state: str, cwd: str, model: str) -> tuple[list[dict], dict]:
    prompt = prompt_of(harness, args)
    m = re.search(r"^title: (.*)$", prompt, re.MULTILINE)
    title = m.group(1).strip() if m else ""
    with open(os.path.join(state, "judge.json"), encoding="utf-8") as f:
        plan = json.load(f)
    entry: object = "PASS"
    for key, entries in plan.items():
        if key in title:
            entry = pick(
                entries, count(state, "judge-" + hashlib.sha256(key.encode("utf-8")).hexdigest()[:16])
            )
            break
    if isinstance(entry, str):
        entry = {"verdict": VERDICTS[entry]}
    assert isinstance(entry, dict)
    verdict = entry.get("verdict") or VERDICTS["PASS"]
    read = entry.get("read") or first_file(cwd)
    if harness == "claude":
        tool = entry.get("tool") or "Read"
        lines = claude_judge(args, cwd, model, verdict, tool, read)
    else:
        # P0-CONFIRM: an agy read tool name from judge.AGY_R0_READ_TOOLS (allowlisted).
        tool = entry.get("tool") or "view_file"
        lines = agy_judge(args, cwd, model, verdict, tool, read)
    record = {"harness": harness, "model": model, "cwd": cwd, "title": title, "verdict": verdict["verdict"]}
    record.update(tool=tool, read=read, pid=os.getpid())
    append_line(os.path.join(state, "judges.jsonl"), record)
    return lines, {}


def build(harness: str, args: list[str], state: str, cwd: str, model: str) -> tuple[list[dict], dict]:
    m = re.search(r"작업 카드 (C\d{5})", " ".join(args))
    card = m.group(1) if m else "unknown"
    n = count(state, card)
    count(state, f"{card}.{harness}")
    with open(os.path.join(state, "behave.json"), encoding="utf-8") as f:
        cfg = json.load(f)
    b = pick(cfg.get(card) or cfg.get("*") or ["done"], n)
    if isinstance(b, str):
        b = {"do": b}
    do = b.get("do", "done")
    env: dict[str, str] = {"FAKE_MAX_LIFETIME": str(float(b.get("s", 0)) + 30)}
    info: dict = {"card": card, "attempt": n, "do": do}
    make = claude_build if harness == "claude" else agy_build
    if do == "done":
        for rel in b.get("delete", ()):
            os.unlink(os.path.join(cwd, rel))
        for rel, text in (b.get("files") or {f"notes/{card}.txt": "work\n"}).items():
            path = os.path.join(cwd, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)
        for rel, target in (b.get("links") or {}).items():
            path = os.path.join(cwd, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            os.symlink(target, path)
        lines = make(args, cwd, model, DONE)
    elif do == "nochange":
        lines = make(args, cwd, model, DONE)
    elif do == "blocked":
        lines = make(args, cwd, model, BLOCKED)
    elif do == "quota":
        lines = claude_quota(args, cwd, model, b["reset"])
        env["FAKE_EXIT"] = "1"
    elif do in ("sleep", "hang"):
        lines = make(args, cwd, model, DONE)[:1]  # init only, then wait
        env["FAKE_SLEEP"] = str(b.get("s", 30))
        if do == "sleep":
            sigint = {"type": "result", "subtype": "error_during_execution", "is_error": True}
            if harness == "agy":
                sigint = {"type": "result", "status": "CANCELLED", "conversation_id": "c1"}
            env.update(FAKE_SIGINT_LINE=json.dumps(sigint), FAKE_SIGINT_EXIT="130")
        else:
            # Ignored dispositions survive exec and fork: the grandchild ignores them too.
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            child = subprocess.Popen(
                [sys.executable, "-I", "-S", "-c", f"import time; time.sleep({float(b.get('s', 30))})"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            info["child"] = child.pid
            env.update(FAKE_IGNORE_SIGINT="1", FAKE_IGNORE_SIGTERM="1")
    else:
        raise SystemExit(f"fake_worker: unknown behaviour {do!r}")
    return lines, {"env": env, "info": info}


def main(argv: list[str]) -> None:
    harness, state, args = argv[1], argv[2], argv[3:]
    write_json(os.path.join(state, "env", f"{harness}-{os.getpid()}.json"), dict(os.environ))
    cwd = os.getcwd()
    model = flag(args, "--model") or "m"
    if is_judge(harness, args):
        role = "judge"
        lines, extra = judge(harness, args, state, cwd, model)
    else:
        role = "worker"
        lines, extra = build(harness, args, state, cwd, model)
    info = {"pid": os.getpid(), "pgid": os.getpgrp(), "harness": harness, "role": role, "cwd": cwd}
    info.update(extra.get("info", {}))
    append_line(os.path.join(state, "procs.jsonl"), info)
    stream = os.path.join(state, "streams", f"{os.getpid()}.jsonl")
    with open(stream, "w", encoding="utf-8") as f:
        for line in lines:
            f.write(json.dumps(line, ensure_ascii=False) + "\n")
    env = dict(os.environ)
    env.update(extra.get("env", {}))
    env["FAKE_FIXTURE"] = stream
    env.setdefault("FAKE_MAX_LIFETIME", "30")
    os.execve(sys.executable, [sys.executable, "-I", "-S", FAKE_CLI], env)


if __name__ == "__main__":
    main(sys.argv)
