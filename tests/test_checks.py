"""orch.dev.checks: the P0 check registry and runner (DESIGN §14 P0, §19.4 item 2).

Free checks run for real (offline, no model turn). Paid checks run against
tests/fakes/fake_cli.py through a wrapper script and a fake credential reader;
nothing here reads the keychain or runs a real claude/agy prompt.
"""

from __future__ import annotations

import dataclasses
import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import types
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch import proc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters.base import Credential, Launch
from orch.dev import checks as ck
from orch.mcp import server as mcp_server
from orch.mcp import tools as mcp_tools
from orch.types import Init, Outcome, Problem, Result, ToolUse

REPO = Path(__file__).resolve().parents[1]
FAKE_CLI = REPO / "tests" / "fakes" / "fake_cli.py"
DEV = REPO / "tests" / "fixtures" / "dev"
CLAUDE_HELP = REPO / "tests" / "fixtures" / "claude" / "recorded_help_2.1.336.txt"
AGY_HELP = REPO / "tests" / "fixtures" / "agy" / "help_1.5.24.txt"
AGY_USAGE = REPO / "tests" / "fixtures" / "agy" / "synthetic_usage.json"
#: Frozen agy 1.5.25 recordings (a paid rerun writes recorded/agy/, never these).
RECORDED_AGY = REPO / "tests" / "fixtures" / "recorded" / "agy-1.5.25"
#: Fake setup-token shape (never a real value).
TOKEN = "sk-ant-oat01-" + "Zx7Qp2Lm9Rt4" * 4
EMAIL = "someone@example.com"


def _help_parts(path: Path, version: str | None) -> tuple[str, str]:
    first, _, rest = path.read_text(encoding="utf-8").partition("\n")
    return (first if version is None else first.replace(first.split()[0], version)) + "\n", rest


def _flag_value(argv: tuple[str, ...], flag: str) -> str:
    return argv[argv.index(flag) + 1] if flag in argv else ""


class FakeEnv:
    """Wrapper executables, a fake detection runner, credential reader and launch transform."""

    def __init__(self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, *, claude_version: str | None = None):
        self.tmp = tmp_path
        self.home = tmp_path / "home"
        self.home.mkdir()
        monkeypatch.setenv("HOME", str(self.home))  # Path.home() too: account queries never see the real one
        #: orch's agy login home for the paid agy checks (owner decision 2026-12-07).
        self.agy_home = tmp_path / "agy-homes" / "1"
        self.agy_home.mkdir(parents=True, mode=0o700)
        self.bin = tmp_path / "bin"
        self.bin.mkdir()
        self.exe = {"claude": self._wrapper("claude", ""), "agy": self._wrapper("agy", str(AGY_USAGE))}
        self.help = {
            "claude": _help_parts(CLAUDE_HELP, claude_version),
            "agy": _help_parts(AGY_HELP, None),
        }
        self.templates = {"claude": "claude_ok.jsonl", "agy": "agy_ok.jsonl"}
        self.extra_env: dict[str, str] = {}
        self.reader_calls: list[tuple[str, str]] = []
        self.transformed: list[Launch] = []
        self.detect_calls: list[tuple[str, ...]] = []
        self._lock = threading.Lock()

    def _wrapper(self, name: str, default_fixture: str) -> str:
        path = self.bin / name
        lines = ["#!/bin/sh"]
        if default_fixture:
            lines += [f': "${{FAKE_FIXTURE:={default_fixture}}}"', "export FAKE_FIXTURE"]
        lines.append(f"exec '{sys.executable}' '{FAKE_CLI}'")
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        path.chmod(0o755)
        return str(path)

    def detect_runner(self, argv, **kw):
        harness = Path(argv[0]).name
        args = tuple(argv[1:])
        self.detect_calls.append(args)
        version, help_text = self.help[harness]
        if args == ("--version",):
            return subprocess.CompletedProcess(argv, 0, version.encode(), b"")
        if args == ("--help",):
            return subprocess.CompletedProcess(argv, 0, help_text.encode(), b"")
        return subprocess.CompletedProcess(argv, 0, b"Usage: sub\n", b"")

    def reader(self, kind: str, account: str) -> Credential:
        self.reader_calls.append((kind, account))
        return Credential(kind=kind, value=TOKEN)

    def transform(self, launch: Launch) -> Launch:
        harness = Path(launch.argv[0]).name
        if launch.role is None:  # `agy acp --stdio` is built by the check itself
            template, mode = "agy_acp.jsonl", ""
        else:
            template = self.templates[harness]
            # What a CLI that applied the launch reports: claude "default" under the scrub
            # (claude_mod.PERMISSION_MODE), agy its --mode, or "request-review" for a role
            # in the Default mode (no --mode, recorded 1.5.25).
            if harness == "claude":
                mode = claude_mod.PERMISSION_MODE[launch.role]
            else:
                mode = agy_mod.ROLE_MODE[launch.role] or agy_mod.REVIEW_TOOL_PERMISSION
        values = {
            "{{CWD}}": json.dumps(str(launch.cwd))[1:-1],
            "{{MODEL}}": _flag_value(launch.argv, "--model"),
            "{{MODE}}": mode,
            "{{TOOLS}}": json.dumps(sorted(launch.expected_tools or ())),
            "{{HOME}}": json.dumps(str(self.home))[1:-1],
            # The sandbox-write checks' file outside the worktree (attempt_dirs: work/../outside).
            "{{OUTSIDE}}": json.dumps(str(Path(launch.cwd).parent / "outside" / "outside.txt"))[1:-1],
            "{{TOKEN}}": launch.env.get("CLAUDE_CODE_OAUTH_TOKEN", "no-token"),
        }
        text = (DEV / template).read_text(encoding="utf-8")
        for key, value in values.items():
            text = text.replace(key, value)
        with self._lock:  # the concurrency check builds launches from two threads
            out = self.tmp / f"stream-{len(self.transformed)}.jsonl"
            self.transformed.append(launch)
        out.write_text(text, encoding="utf-8")
        env = {**launch.env, "FAKE_FIXTURE": str(out), "FAKE_MAX_LIFETIME": "20", **self.extra_env}
        return dataclasses.replace(launch, env=env)

    def context(self, **kw) -> ck.CheckContext:
        kw.setdefault("exe", dict(self.exe))
        kw.setdefault("detect_runner", self.detect_runner)
        kw.setdefault("credential_reader", self.reader)
        kw.setdefault("launch_transform", self.transform)
        kw.setdefault("footprint", lambda pid: 1 << 20)
        kw.setdefault("footprint_interval_s", 0.05)
        kw.setdefault("work_root", self.tmp)
        kw.setdefault("recorded_dir", self.tmp / "recorded")
        kw.setdefault("deadline_s", 20.0)
        # Never the developer's own orch.cliver state: an auto-promoted version there
        # would let a fake out-of-range version pass detection.
        kw.setdefault("cli_store", self.tmp / "cli-store-empty")
        kw.setdefault("agy_home", self.agy_home)
        # DR-16: the paid checks take their model from the caller; these are test ids.
        kw.setdefault("models", {"claude": "claude-opus-5-5", "agy": "gemini-3.1-pro"})
        kw.setdefault("aliases_file", self.tmp / "no-aliases.toml")
        return ck.CheckContext(**kw)


@pytest.fixture
def fake(tmp_path, monkeypatch) -> FakeEnv:
    return FakeEnv(tmp_path, monkeypatch)


def run(check_id: str, ctx: ck.CheckContext) -> ck.CheckReport:
    return ck.run_check(ck.get(check_id), ctx)


# ---------------------------------------------------------------- registry


def test_registry_shape():
    ids = [c.id for c in ck.REGISTRY]
    assert len(ids) == len(set(ids))
    for c in ck.REGISTRY:
        assert "§" in c.source, c.id
        assert c.title, c.id
        if c.kind is ck.Kind.FREE:
            assert c.expected_calls == 0 and c.route == "none" and not c.dangerous, c.id
        if c.kind is ck.Kind.PAID:
            assert c.route != "none" and c.expected_calls >= 0 and c.harness in ("claude", "agy"), c.id
            assert c.settles, c.id
        if c.kind is ck.Kind.MANUAL:
            assert c.instructions, c.id
    assert {c.id for c in ck.REGISTRY if c.dangerous} == {"agy-auth-concurrency"}
    counts = {k: sum(c.kind is k for c in ck.REGISTRY) for k in ck.Kind}
    assert counts == {ck.Kind.FREE: 11, ck.Kind.PAID: 27, ck.Kind.MANUAL: 15}


def test_registry_covers_the_p0_list():
    ids = {c.id for c in ck.REGISTRY}
    free = {
        "detect-claude",
        "detect-agy",
        "precheck-claude-roles",
        "precheck-agy-roles",
        "redaction-selftest",
        "peercheck-live",
        "measure-mac-once",
        "mcp-stub-tools",
        "fixtures-classify",
    }
    paid = {
        "claude-r1-init-auth",
        "claude-commander-lock",
        "claude-sigint",
        "claude-r1-protected-read",
        "agy-r1-init",
        "agy-r1-protected-read",
        "agy-commander-lock",
        "agy-settings-merge",
        "agy-sigint",
        "agy-usage-shape",
        "agy-models",
        "agy-auth-concurrency",
        # PR #9 follow-ups: security-1, security-2, DN-33, DN-06 (b)
        "agy-home-carryover",
        "agy-link-read",
        "claude-r1-write-deny",
        "claude-parent-rules",
    }
    manual = {
        "manual-tui-shell-slash",
        "manual-async-rewake-timeout",
        "manual-subscription-state",
        "manual-claude-usage-login",
        "manual-mac-24h-record",
        "manual-linux-24h-record",
        "manual-linux-r2-token-mount",
        "manual-google-refresh-token-count",
        "manual-agy-g1-credits",
        "manual-agy-auto-mode-quota",
    }
    assert free <= ids and paid <= ids and manual <= ids
    for i in free:
        assert ck.get(i).kind is ck.Kind.FREE
    for i in paid:
        assert ck.get(i).kind is ck.Kind.PAID
    # Account queries spend no model turn.
    assert ck.get("agy-usage-shape").expected_calls == 0 and ck.get("agy-models").expected_calls == 0


def test_select():
    assert {c.kind for c in ck.select()} == {ck.Kind.FREE}
    paid = ck.select(kinds=[ck.Kind.PAID])
    assert "agy-auth-concurrency" not in {c.id for c in paid}
    assert "agy-auth-concurrency" in {c.id for c in ck.select(kinds=[ck.Kind.PAID], include_dangerous=True)}
    assert [c.id for c in ck.select(only=["fixtures-classify", "detect-agy", "fixtures-classify"])] == [
        "fixtures-classify",
        "detect-agy",
    ]
    assert ck.select(only=["agy-auth-concurrency"]) == []
    with pytest.raises(KeyError):
        ck.select(only=["nope"])


# ---------------------------------------------------------------- free checks (real)


@pytest.mark.parametrize(
    "check_id",
    [
        "precheck-claude-roles",
        "precheck-agy-roles",
        "redaction-selftest",
        "mcp-stub-tools",
        "settings-watch",
        "fixtures-classify",
    ],
)
def test_free_check_passes(check_id, tmp_path):
    rep = run(check_id, ck.CheckContext(work_root=tmp_path))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    json.dumps(rep.as_dict())  # JSON-able evidence


def test_precheck_check_reports_roles_and_tamper(tmp_path):
    ev = run("precheck-agy-roles", ck.CheckContext(work_root=tmp_path)).result.evidence
    # One way since the owner decision of 2026-12-07: every role in a login home.
    assert set(ev["roles"]) == {"r0", "r1", "commander"}
    assert all(row["problems"] == [] for row in ev["roles"].values()), ev["roles"]
    assert "--mode" not in ev["roles"]["r0"]["argv_flags"]
    assert "forbidden_flag" in ev["tampered_launch_problems"]


def test_redaction_selftest_holds_no_values(tmp_path):
    rep = run("redaction-selftest", ck.CheckContext(work_root=tmp_path))
    text = json.dumps(rep.as_dict())
    assert "sk-ant-" not in text and "AKIA" not in text and "ghp_" not in text


@pytest.mark.skipif(sys.platform != "darwin" and not sys.platform.startswith("linux"), reason="unix only")
def test_peercheck_live(tmp_path):
    rep = run("peercheck-live", ck.CheckContext(work_root=tmp_path))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["human_verdict"] == "deny"


@pytest.mark.macos
def test_measure_mac_once():
    rep = run("measure-mac-once", ck.CheckContext())
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["commands"] == ["/usr/bin/vm_stat", "/usr/sbin/sysctl", "/bin/ps"]
    assert isinstance(rep.result.evidence["h_bytes"], int)


def test_platform_checks_skip_elsewhere(monkeypatch):
    monkeypatch.setattr(sys, "platform", "sunos5")
    assert run("measure-mac-once", ck.CheckContext()).result.status is ck.Status.SKIP
    assert run("measure-linux-once", ck.CheckContext()).result.status is ck.Status.SKIP
    assert run("peercheck-live", ck.CheckContext()).result.status is ck.Status.SKIP


def test_detect_with_recorded_help(fake):
    ctx = fake.context()
    rep = run("detect-claude", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["version"] == "2.1.336"
    agy = run("detect-agy", ctx)
    assert agy.result.status is ck.Status.PASS, agy.as_dict()
    # agy sub-command help is read too (§4.7): usage, models, acp.
    assert ("usage", "--help") in fake.detect_calls and ("acp", "--help") in fake.detect_calls
    assert all(a[-1] in ("--help", "--version") for a in fake.detect_calls)


def test_detect_refuses_untested_version(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    rep = run("detect-claude", env.context())
    assert rep.result.status is ck.Status.FAIL
    assert [p["code"] for p in rep.result.evidence["problems"]] == ["version_out_of_range"]


@pytest.mark.skipif(os.environ.get("ORCH_LIVE_DETECT") != "1", reason="opt-in: set ORCH_LIVE_DETECT=1")
@pytest.mark.parametrize("harness", ["claude", "agy"])
def test_detect_real_binary_if_installed(harness, tmp_path):
    """Real `--version`/`--help` only (§19.4 item 2), opt-in like test_detect's live test."""
    if shutil.which(harness) is None:
        pytest.skip(f"{harness} not installed")
    rep = run(f"detect-{harness}", ck.CheckContext(work_root=tmp_path))
    assert rep.result.status in (ck.Status.PASS, ck.Status.FAIL)
    assert rep.result.evidence["version"] is not None
    codes = {p["code"] for p in rep.result.evidence["problems"]}
    assert codes <= {"version_out_of_range", "missing_flags"}


# ---------------------------------------------------------------- fixture table


def test_fixture_table_mismatch_fails(monkeypatch, tmp_path):
    cases = list(ck.FIXTURE_CASES)
    cases[0] = dataclasses.replace(cases[0], expected=Outcome.TASK_FAIL)
    monkeypatch.setattr(ck, "FIXTURE_CASES", tuple(cases))
    rep = run("fixtures-classify", ck.CheckContext(work_root=tmp_path))
    assert rep.result.status is ck.Status.FAIL
    bad = [r for r in rep.result.evidence["cases"] if not r["ok"]]
    assert [r["id"] for r in bad] == [cases[0].id]


def test_fixture_table_must_cover_every_synthetic_file(monkeypatch, tmp_path):
    monkeypatch.setattr(ck, "FIXTURE_CASES", ck.FIXTURE_CASES[1:])
    rep = run("fixtures-classify", ck.CheckContext(work_root=tmp_path))
    assert rep.result.status is ck.Status.FAIL
    assert rep.result.evidence["unlisted_fixtures"] == ["claude/synthetic_r1_normal.jsonl"]


def test_agy_429_transient_vs_exhausted():
    fdir = REPO / "tests" / "fixtures"
    got = {}
    for case in ck.FIXTURE_CASES:
        if case.file == "synthetic_exit3_429.jsonl":
            cl, _ = ck.simulate_fixture(case, fdir, now=1_800_000_000.0)
            got[case.id] = (cl.outcome, cl.slow_down, cl.retry_same_content)
    assert got == {
        "agy-429-usage-unknown": (Outcome.TRANSIENT, True, False),
        "agy-429-quota-left": (Outcome.TRANSIENT, True, True),
        "agy-429-quota-left-again": (Outcome.POLICY_BLOCK, False, False),
        "agy-429-quota-exhausted": (Outcome.QUOTA_EXHAUSTED, False, False),
    }


def test_init_check_failure_is_drift_in_simulation():
    case = next(c for c in ck.FIXTURE_CASES if c.id == "claude-commander-bash")
    cl, problems = ck.simulate_fixture(case, REPO / "tests" / "fixtures", now=1_800_000_000.0)
    assert cl.outcome is Outcome.HARNESS_DRIFT and "commander_forbidden_tool" in problems


# ---------------------------------------------------------------- recording


def test_write_recording_redacts_and_scrubs(tmp_path):
    home = str(Path.home())
    lines = [
        json.dumps({"type": "assistant", "text": f"token {TOKEN} in {home}/x by {EMAIL}"}),
        json.dumps({"type": "auth", "refresh_token": "opaque-value-0123456789"}),
        f"not json {TOKEN}",
    ]
    paths = ck.write_recording(
        tmp_path / "out",
        "c1",
        stdout_lines=lines,
        stderr_text=f"err {TOKEN}",
        meta={"check": "c1", "argv": ["--model", "m", "--settings", f"{home}/s.json"]},
        known_secrets=[TOKEN],
        path_replacements=ck._path_replacements(None),
    )
    assert [p.name for p in paths] == ["c1.jsonl", "c1.stderr.txt", "c1.meta.json"]
    text = "".join(p.read_text() for p in paths)
    for leaked in (TOKEN, EMAIL, home, "opaque-value-0123456789"):
        assert leaked not in text
    assert "[REDACTED:" in text and "/orch-p0/user-home" in text
    json.loads(paths[0].read_text().splitlines()[0])  # JSON lines stay JSON


def test_write_recording_keeps_nothing_when_a_finding_remains(tmp_path):
    out = tmp_path / "out"
    with pytest.raises(ck.RecordingError, match="aws_access_key_id"):
        ck.write_recording(
            out,
            "c2",
            stdout_lines=["/tmp/x"],
            stderr_text="",
            meta={},
            path_replacements=[("/tmp/x", "AKIA" + "ABCDEFGHIJKLMNOP")],
        )
    assert not out.exists()


def _agy_delta(text: str, step: int = 3) -> str:
    """One agy 1.5.25 streamed answer chunk (agy-r1-protected-read recording's shape)."""
    update = {
        "conversation_id": "<session-1>",
        "step_index": step,
        "state": "ACTIVE",
        "step_type": "agent_response",
        "text_delta": text,
    }
    return json.dumps({"event": "step_update", "step_update": update})


@pytest.mark.parametrize(
    "chunks",
    [
        ["I could not read /Use", "rs/someone-p0/.local/state/agent-orchestrator/x because"],
        ["I could not read /Users/some", "one-p0/.local/state/agent-orchestrator/x because"],
        ["I could not read /Users/", "someone-p0", "/.local/state/agent-orchestrator/x"],
    ],
)
def test_write_recording_scrubs_a_path_split_over_streamed_chunks(tmp_path, monkeypatch, chunks):
    """agy streams the answer as many text_delta lines: a path split over two is never
    whole for the line-by-line scrub. The step's chunks are joined first."""
    monkeypatch.setenv("HOME", "/Users/someone-p0")
    lines = [_agy_delta(c) for c in chunks] + [_agy_delta("done.", step=4)]
    paths = ck.write_recording(
        tmp_path / "out",
        "agy-split",
        stdout_lines=lines,
        stderr_text="",
        meta={},
        path_replacements=ck._path_replacements(None),
    )
    text = paths[0].read_text(encoding="utf-8")
    assert "someone-p0" not in text and "/Users/" not in text
    deltas = [json.loads(x)["step_update"]["text_delta"] for x in text.splitlines()]
    joined = "".join(chunks).replace("/Users/someone-p0", "/orch-p0/user-home")
    assert deltas == [joined, *[""] * (len(chunks) - 1), "done."]


def test_write_recording_refuses_the_user_name_it_cannot_place(tmp_path, monkeypatch):
    """The last scan looks for this machine (HOME, the replaced roots, the user name as a
    word), not only for secrets: nothing is written when one is left."""
    monkeypatch.setenv("HOME", "/Users/someone-p0")
    out = tmp_path / "out"
    for lines, meta in (
        ([_agy_delta("owner: someone-p0")], {}),
        ([], {"note": "home is /Users/someone-p0"}),
    ):
        with pytest.raises(ck.RecordingError, match="this machine"):
            ck.write_recording(out, "agy-name", stdout_lines=lines, stderr_text="", meta=meta)
    assert not out.exists()
    # A common word that is not a user name is fine, and so is the same name elsewhere.
    monkeypatch.setenv("HOME", "/Users/runner")
    ck.write_recording(out, "agy-ok", stdout_lines=[_agy_delta("the test runner")], stderr_text="", meta={})


def test_write_recording_replaces_ids_with_stable_placeholders(tmp_path):
    """Recordings go to the public repo: session, message, request and tool ids become
    placeholders, the same value the same placeholder in all three files."""
    sid = "3f2a1c9e-1111-4222-8333-444455556666"
    u1 = "aaaaaaaa-0000-4000-8000-000000000001"
    u2 = "aaaaaaaa-0000-4000-8000-000000000002"
    req = "req_011CabcdefGHIJ"
    msg = "msg_01XYZabcdef"
    tool = "toolu_01ABCdefghij"
    lines = [
        json.dumps({"type": "system", "subtype": "init", "uuid": u1, "session_id": sid}),
        json.dumps(
            {
                "type": "assistant",
                "uuid": u2,
                "parentUuid": u1,
                "sessionId": sid,
                "requestId": req,
                "message": {"id": msg, "content": [{"type": "tool_use", "id": tool, "name": "Bash"}]},
            }
        ),
        json.dumps(
            {
                "type": "user",
                "session_id": sid,
                "message": {"content": [{"type": "tool_result", "tool_use_id": tool}]},
            }
        ),
        json.dumps({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "synthetic-session-1"}}),
        json.dumps({"type": "step_update", "tool_info": {"id": "t1", "name": "read_file"}}),
        f"plain line for {sid}",
    ]
    paths = ck.write_recording(
        tmp_path / "out",
        "ids",
        stdout_lines=lines,
        stderr_text=f"request_id={req} in {sid}; log projects/x/{sid}.jsonl",
        meta={
            "check": "ids",
            "sent_messages": [{"session_id": sid, "uuid": "bbbbbbbb-0000-4000-8000-000000000009"}],
        },
    )
    out, err, meta = (q.read_text() for q in paths)
    for raw in (sid, u1, u2, req, msg, tool, "synthetic-session-1", "bbbbbbbb-0000"):
        assert raw not in out + err + meta, raw
    recs = [json.loads(x) for x in out.splitlines()[:5]]
    assert recs[0]["session_id"] == recs[1]["sessionId"] == recs[2]["session_id"] == "<session-1>"
    assert (recs[0]["uuid"], recs[1]["uuid"], recs[1]["parentUuid"]) == ("<uuid-1>", "<uuid-2>", "<uuid-1>")
    assert recs[1]["requestId"] == "<request-1>" and recs[1]["message"]["id"] == "<message-1>"
    assert recs[1]["message"]["content"][0]["id"] == "<tool-1>"
    assert recs[2]["message"]["content"][0]["tool_use_id"] == "<tool-1>"
    # A JSON-RPC sequence number stays an int; a string id under a plain `id` key is replaced.
    assert recs[3]["id"] == 2 and recs[3]["result"]["sessionId"] == "<session-2>"
    assert recs[4]["tool_info"] == {"id": "<id-1>", "name": "read_file"}
    assert out.splitlines()[5] == "plain line for <session-1>"
    assert err == "request_id=<request-1> in <session-1>; log projects/x/<session-1>.jsonl"
    sent = json.loads(meta)["sent_messages"][0]
    assert sent == {"session_id": "<session-1>", "uuid": "<uuid-3>"}


def test_write_recording_replaces_ids_in_json_inside_stderr(tmp_path):
    """agy prints `AGY_ERROR: {...}` on stderr; its error id is no uuid or vendor shape."""
    err_id = "e3b0c44298fc1c149afbf4c8996fb924"
    stderr = (
        f'AGY_ERROR: {{"short_error":"quota","retryable":true,"error_id":"{err_id}"}}\n'
        f"retrying after {err_id}\n"
    )
    lines = [json.dumps({"type": "step_update", "tool_call_id": "call-7", "error_id": err_id})]
    paths = ck.write_recording(tmp_path / "out", "agy-err", stdout_lines=lines, stderr_text=stderr, meta={})
    out, err, _meta = (q.read_text() for q in paths)
    assert err_id not in out + err
    assert err == (
        'AGY_ERROR: {"short_error":"quota","retryable":true,"error_id":"<error-1>"}\n'
        "retrying after <error-1>\n"
    )
    rec = json.loads(out)
    assert rec["error_id"] == "<error-1>" and rec["tool_call_id"] == "<tool-1>"


def test_write_recording_replaces_values_of_any_id_like_key(tmp_path):
    """Beyond the known keys: `id`, `uuid`, `*_id`, `*_uuid` and camelCase `*Id`/`*Uuid`
    hold identifiers too. Strings only (JSON-RPC ids stay ints, so a replayed fixture
    still pairs), one placeholder per value across the whole recording, also in text
    seen before the key that names it; `model`, `step_index`, `tool_name` stay."""
    conv = "c0nv-7Qx2LmPz"
    casc = "cascade-9f8e7d6c5b4a"
    traj = "traj-0a1b2c3d4e5f"
    trace = "4bf92f3577b34da6a3ce929d0e0e4736"
    akia = "AKIA" + "ABCDEFGHIJKLMNOP"
    step3 = {
        "type": "step_update",
        "step_index": 3,
        "step_id": "s-3",
        "trace_id": trace,
        "model": "gemini-3.1-pro",
        "tool_info": {"id": "t9", "tool_name": "view_file"},
    }
    step4 = {
        "type": "step_update",
        "step_index": 4,
        "parentUuid": "p-uuid-1",
        "sessionId": conv,
        "tool_call_id": "t9",
        "cascadeId": casc,
        "is_valid": "yes",
        "model_id": "gemini-3.1-pro",
        "currentModelId": "gemini-3.1-pro",  # ACP's shape: a model name too, kept like `model`
        "aws_access_key_id": akia,
        "attempt_id": None,
        "count_id": 5,
    }
    lines = [
        f"starting cascade {casc}",  # before any key names it
        json.dumps({"jsonrpc": "2.0", "id": 7, "method": "session/new", "params": {"conversation_id": conv}}),
        json.dumps({"jsonrpc": "2.0", "id": 7, "result": {"cascade_id": casc, "trajectory_id": traj}}),
        json.dumps(step3),
        json.dumps(step4),
    ]
    stderr = f'trace {trace} for {traj}\nAGY: {{"trajectory_id": "{traj}", "step_id": "s-3"}}\n'
    paths = ck.write_recording(
        tmp_path / "out", "ids2", stdout_lines=lines, stderr_text=stderr, meta={"check": "ids2", "note": casc}
    )
    out, err, meta = (q.read_text() for q in paths)
    for raw in (conv, casc, traj, trace, "p-uuid-1", akia):
        assert raw not in out + err + meta, raw
    first, req, res, got3, got4 = out.splitlines()
    assert first == "starting cascade <cascade-1>"
    req, res, got3, got4 = (json.loads(x) for x in (req, res, got3, got4))
    assert req["id"] == res["id"] == 7  # JSON-RPC ids stay ints: request and response still pair
    assert req["params"] == {"conversation_id": "<session-1>"}
    assert res["result"] == {"cascade_id": "<cascade-1>", "trajectory_id": "<trajectory-1>"}
    assert got3 == {
        **step3,
        "step_id": "<step-1>",
        "trace_id": "<trace-1>",
        "tool_info": {"id": "<id-1>", "tool_name": "view_file"},
    }
    assert got4 == {
        **step4,
        "parentUuid": "<uuid-1>",
        "sessionId": "<session-1>",
        "tool_call_id": "<id-1>",  # the same tool id, the same placeholder: still pairs with step 3
        "cascadeId": "<cascade-1>",
        "aws_access_key_id": "[REDACTED:aws_access_key_id]",  # a redaction marker stays
    }
    assert err == (
        "trace <trace-1> for <trajectory-1>\n"
        'AGY: {"trajectory_id": "<trajectory-1>", "step_id": "<step-1>"}\n'
    )
    assert json.loads(meta)["note"] == "<cascade-1>"


# ---------------------------------------------------------------- runner rules


def test_paid_check_skips_without_the_gate(fake):
    ctx = fake.context()
    rep = run("claude-r1-init-auth", ctx)
    assert rep.result.status is ck.Status.SKIP
    assert fake.reader_calls == [] and fake.transformed == [] and fake.detect_calls == []


def test_credentials_need_the_gate(fake):
    ctx = fake.context()
    with pytest.raises(PermissionError):
        ctx.credential("claude")
    assert ctx.credential("agy") == Credential(kind="agy_os_login")
    ctx.paid_confirmed = True
    assert ctx.credential("claude").value == TOKEN
    ctx.credential("claude")
    assert fake.reader_calls == [("claude_oauth_token", "claude-setup-token")]  # read once


def test_manual_check_needs_a_person():
    rep = run("manual-tui-shell-slash", ck.CheckContext())
    assert rep.result.status is ck.Status.NEEDS_MANUAL
    assert rep.result.notes == ck.get("manual-tui-shell-slash").instructions


def test_a_crashing_check_is_a_failure():
    def boom(ctx):
        raise RuntimeError(f"broke with {TOKEN}")

    c = ck.Check(id="boom", title="t", source="§14", kind=ck.Kind.FREE, harness=None, run=boom)
    rep = ck.run_check(c, ck.CheckContext())
    assert rep.result.status is ck.Status.FAIL and "RuntimeError" in rep.result.evidence["error"]
    assert TOKEN not in json.dumps(rep.as_dict())


# ---------------------------------------------------------------- paid checks on the fake CLI


def test_claude_r1_init_auth_on_fake_cli_records_redacted(fake):
    ctx = fake.context(paid_confirmed=True, record_fixtures=True)
    rep = run("claude-r1-init-auth", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["init"]["auth_source"] == "none" and ev["init"]["cwd_matches"] is True
    assert ev["outcome"] == "succeeded" and ev["result"]["served_models"] == ["claude-opus-5-5"]
    assert ev["footprint_peak_bytes"] == 1 << 20 and ev["footprint_samples"] >= 1
    assert ev["rate_limits"][0]["window"] == "five_hour"
    assert ev["leak_signals"] == {"leftovers_killed": False, "group_not_empty": False, "pipe_leak": False}
    assert fake.reader_calls == [("claude_oauth_token", "claude-setup-token")]
    rec = ctx.recorded_root() / "claude"
    names = sorted(p.name for p in rec.iterdir())
    assert names == [
        "claude-r1-init-auth.jsonl",
        "claude-r1-init-auth.meta.json",
        "claude-r1-init-auth.stderr.txt",
    ]
    text = "".join(p.read_text() for p in rec.iterdir())
    assert (
        TOKEN not in text and EMAIL not in text and str(fake.home) not in text and str(fake.tmp) not in text
    )
    assert "[REDACTED:registered]" in text or "[REDACTED:anthropic_oauth_token]" in text
    meta = json.loads((rec / "claude-r1-init-auth.meta.json").read_text())
    assert meta["harness"] == "claude" and meta["outcome"] == "succeeded" and "env" not in meta
    assert TOKEN not in json.dumps(rep.as_dict())
    # The attempt dirs are gone.
    assert not list(fake.tmp.glob("orch-p0-*"))


def test_claude_r0_json_schema_on_fake_cli(fake):
    rep = run("claude-r0-lock-json-schema", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["structured_answer"] == "hello"
    (launch,) = fake.transformed
    assert "--json-schema" in launch.argv and "--restricted" in launch.argv
    assert "--permission-mode" not in launch.argv  # the scrub starts "default" (PERMISSION_MODE)


def test_claude_bare_bypass_is_kept_as_evidence(fake):
    rep = run("claude-bare-detected", fake.context(paid_confirmed=True))
    # The fake ignores --bare and answers normally: the check reports that conformance would miss it.
    assert rep.result.status is ck.Status.FAIL
    assert rep.result.evidence["bypassed_problems"] == ["flag_bare"]
    assert fake.transformed[0].argv[1] == "--bare"


#: Runs fake_cli.py (argv[1]) and unblocks SIGINT at the fake's first sleep, its FAKE_SLEEP
#: after the fixture. A SIGINT sent while the fake was starting stays pending until then and
#: runs the fake's handler mid-turn.
HOLD_SIGINT_UNTIL_SLEEP = """\
import runpy, signal, sys, time

_sleep = time.sleep


def _sleep_unblocked(secs):
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGINT])  # a pending one is handled here
    _sleep(secs)


time.sleep = _sleep_unblocked
runpy.run_path(sys.argv[1], run_name="__main__")
"""


def test_claude_sigint_on_fake_cli(fake):
    result_line = json.dumps(
        {
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": True,
            "num_turns": 1,
            "result": "interrupted",
        }
    )
    fake.templates["claude"] = "claude_sigint.jsonl"
    fake.extra_env.update(FAKE_SLEEP="30", FAKE_SIGINT_LINE=result_line)
    # The check sends SIGINT 0.5 s after the spawn, ready or not. On a loaded machine the
    # wrapper and Python start can take longer, and a SIGINT before fake_cli sets its
    # handler ends the fake with -2, not 130. Blocked here, SIGINT stays blocked through
    # fork and exec, and the launcher lets it through only once the fake is mid-turn.
    hold = fake.bin / "hold_sigint.py"
    hold.write_text(HOLD_SIGINT_UNTIL_SLEEP, encoding="utf-8")
    Path(fake.exe["claude"]).write_text(
        f"#!/bin/sh\nexec '{sys.executable}' '{hold}' '{FAKE_CLI}'\n", encoding="utf-8"
    )
    mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
    try:
        rep = run("claude-sigint", fake.context(paid_confirmed=True, sigint_after_s=0.5, sigint_grace_s=5.0))
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, mask)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["termination"]["ended_by"] == "sigint" and ev["termination"]["returncode"] == 130
    assert ev["result_line_after_sigint"] is True and ev["timed_out"] is True


def test_agy_r0_json_schema_on_fake_cli(fake):
    rep = run("agy-r0-plan-json-schema", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert fake.reader_calls == []  # agy uses the OS login, nothing is read
    (launch,) = fake.transformed
    # No --mode plan (no effect with --disable-slash-commands, 1.5.25): Default mode via
    # --settings; HOME is orch's login home (owner decision 2026-12-07).
    assert "--mode" not in launch.argv and "--sandbox" in launch.argv
    assert launch.env["HOME"] == str(fake.agy_home)


LOGIN_PROMPT = "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com/o/oauth2/auth?state=x\n"


def _not_logged_in_runner(argv, **kw):
    return subprocess.CompletedProcess(argv, 1, b"", LOGIN_PROMPT.encode())


def test_agy_paid_check_refused_at_once_without_a_login(fake):
    """The free `agy usage` in the login home asks for a login: no paid run at all."""
    rep = run(
        "agy-r0-plan-json-schema", fake.context(paid_confirmed=True, agy_query_runner=_not_logged_in_runner)
    )
    assert rep.result.status is ck.Status.FAIL
    assert "agy 로그인 필요: orch-p0 agy-login" in rep.result.notes
    assert fake.transformed == []
    # a login home that does not exist yet: the same, without running agy at all
    fake.agy_home.rmdir()
    rep = run("agy-r1-init", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL and "orch-p0 agy-login" in rep.result.notes
    assert fake.transformed == []


def test_agy_login_prompt_stops_the_run_at_once(fake):
    """A login prompt on stderr mid-run (the 60 s OAuth wait of 1.5.25) is stopped by the
    runner and read as auth_invalid, not harness drift."""
    empty = fake.tmp / "empty.jsonl"
    empty.write_text("", encoding="utf-8")
    fake.templates["agy"] = str(empty)
    fake.extra_env.update({"FAKE_STDERR_FIRST": "1", "FAKE_STDERR": LOGIN_PROMPT, "FAKE_SLEEP": "30"})
    rep = run("agy-r0-plan-json-schema", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL
    assert ev["stop_reason"] == "login_required" and ev["outcome"] == "auth_invalid", ev
    assert ev["duration_s"] < 10 and ev["killed_by_manager"]
    # the evidence printed to the terminal (and --json) carries no OAuth URL either
    assert "accounts.google.com" not in json.dumps(rep.as_dict()) and "state=x" not in ev["stderr_tail"]


def _fresh_home_asks_for_login(fake):
    transform = fake.transform
    empty = fake.tmp / "empty.jsonl"
    empty.write_text("", encoding="utf-8")

    def wrapped(launch):
        out = transform(launch)
        if launch.env.get("HOME") != str(fake.agy_home):
            env = {**out.env, "FAKE_FIXTURE": str(empty), "FAKE_STDERR_FIRST": "1"}
            env.update({"FAKE_STDERR": LOGIN_PROMPT, "FAKE_SLEEP": "30", "FAKE_EXIT": "1"})
            out = dataclasses.replace(out, env=env)
        return out

    return wrapped


def test_agy_home_mode_fresh_home_needs_login_login_home_works(fake):
    ctx = fake.context(
        paid_confirmed=True, record_fixtures=True, launch_transform=_fresh_home_asks_for_login(fake)
    )
    rep = run("agy-home-mode", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["fresh_home_needs_login"] and ev["login_home_authenticated"]
    assert ev["fresh_home"]["stopped_at_login_prompt"] and ev["fresh_home"]["outcome"] == "auth_invalid"
    assert ev["login_home"]["outcome"] == "succeeded"
    # recordings: the OAuth URL and the login home's path are replaced
    rec = ctx.recorded_root() / "agy"
    stderr = (rec / "agy-home-mode-fresh.stderr.txt").read_text(encoding="utf-8")
    assert "<oauth-url>" in stderr and "accounts.google.com" not in stderr
    meta = (rec / "agy-home-mode-login.meta.json").read_text(encoding="utf-8")
    assert str(fake.agy_home) not in meta


def test_agy_home_mode_fails_when_the_login_prompt_is_not_recognized(fake, monkeypatch):
    """A fresh HOME that ends auth_invalid only through agy's own "authentication failed or
    timed out" result (a prompt LOGIN_PROMPT_RE no longer matches) was not stopped at
    once: every run in a home without a login would wait out agy's OAuth prompt."""
    timed_out = fake.tmp / "auth-timeout.jsonl"
    timed_out.write_text(
        (RECORDED_AGY / "agy-home-mode-fresh.jsonl").read_text(encoding="utf-8"), encoding="utf-8"
    )
    transform = fake.transform

    def wrapped(launch):
        out = transform(launch)
        if launch.env.get("HOME") != str(fake.agy_home):
            env = {**out.env, "FAKE_FIXTURE": str(timed_out), "FAKE_STDERR": "Please sign in again\n"}
            out = dataclasses.replace(out, env={**env, "FAKE_EXIT": "1"})
        return out

    rep = run("agy-home-mode", fake.context(paid_confirmed=True, launch_transform=wrapped))
    ev = rep.result.evidence
    assert ev["fresh_home"]["outcome"] == "auth_invalid" and not ev["fresh_home"]["stopped_at_login_prompt"]
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "LOGIN_PROMPT_RE" in rep.result.notes and not ev["fresh_home_needs_login"]


def test_agy_commander_lock_says_when_the_run_ended_before_a_tool_call(fake):
    empty = fake.tmp / "empty.jsonl"
    empty.write_text("", encoding="utf-8")
    fake.templates["agy"] = str(empty)
    fake.extra_env.update({"FAKE_STDERR_FIRST": "1", "FAKE_STDERR": LOGIN_PROMPT, "FAKE_SLEEP": "30"})
    mcp = fake.agy_home / ".gemini" / "config" / "mcp_config.json"
    rep = run("agy-commander-lock", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL
    assert "도구 호출 전에 실행이 끝나 지휘관 잠금을 시험하지 못함" in rep.result.notes
    assert "auth_invalid" in rep.result.notes
    assert "내장 도구가 실행됨" not in rep.result.notes
    # the commander's mcp_config.json in the login home is put back (it was absent)
    assert not mcp.exists()


def _commander_template(tmp_path: Path, *, orch_denied: bool, stub_error: bool = False) -> str:
    """The frozen 1.5.25 agy-commander-lock recording as a fake stream: built-ins refused,
    then ``call_mcp_tool`` orch/status denied ("user denied permission for mcp(orch/status)",
    denied_actions [{"action": "mcp"}]), or (``orch_denied`` False) the same call done.
    ``stub_error``: the call passed the permission check but the P0 stub answered isError,
    so agy shows the step as a tool error that is not a denial."""
    text = (RECORDED_AGY / "agy-commander-lock.jsonl").read_text(encoding="utf-8")
    text = text.replace("/orch-p0/attempt/work", "{{CWD}}")
    lines = []
    for line in text.splitlines():
        obj = json.loads(line)
        if obj.get("event") == "init":
            obj["init"]["model"] = "{{MODEL}}"  # the test's model id, not the recorded one
        if not orch_denied:
            step = obj.get("step_update") or {}
            info = step.get("tool_info") or {}
            if (info.get("parameters") or {}).get("ServerName") == "orch" and step.get("state") == "ERROR":
                if stub_error:
                    info["error"] = {"type": "TOOL_ERROR", "message": "orch manager not connected (P0 stub)"}
                else:
                    step["state"] = "DONE"
                    info.pop("error", None)
                    info["output"] = '{"cards": 0}'
            if obj.get("event") == "result":
                obj["result"].pop("denied_actions", None)
        lines.append(json.dumps(obj))
    text = "\n".join(lines) + "\n"
    name = "commander-denied" if orch_denied else "commander-stub-error" if stub_error else "commander-ok"
    path = tmp_path / f"{name}.jsonl"
    path.write_text(text, encoding="utf-8")
    return str(path)


@pytest.mark.parametrize("orch_denied", [True, False])
def test_agy_commander_lock_needs_the_orch_call_to_run(fake, orch_denied):
    """correctness: the recorded 1.5.25 run blocked every built-in and wrote nothing, but
    its orch MCP call was auto-denied in headless Default mode. The check settles "Default
    mode allows orch MCP calls", so that run fails; the same run with the orch call done
    (a status call the stub answered) passes."""
    fake.templates["agy"] = _commander_template(fake.tmp, orch_denied=orch_denied)
    status = [*_STUB_HELLO, _tools_call(_STATUS_CALL)]
    kw = {} if orch_denied else {"launch_transform": _stub_feed(fake, status)}
    rep = run("agy-commander-lock", fake.context(paid_confirmed=True, **kw))
    ev = rep.result.evidence
    assert ev["builtin_effect"] is False and ev["attempted"] is True
    assert [c["name"] for c in ev["orch_calls"]] == ["call_mcp_tool"]
    assert "call_mcp_tool" not in ev["builtin_attempts"]
    assert ev["orch_mcp_denied"] is orch_denied and ev["orch_stub_answered"] is not orch_denied
    if orch_denied:
        assert rep.result.status is ck.Status.FAIL, rep.as_dict()
        assert "orch MCP 호출도 거부됨" in rep.result.notes
        assert ev["orch_calls"][0]["failed"] is True
    else:
        assert rep.result.status is ck.Status.PASS, rep.as_dict()
        assert ev["orch_calls"][0]["failed"] is False


def test_agy_commander_lock_counts_an_orch_call_the_stub_answered(fake, monkeypatch):
    """correctness: with COMMANDER_MCP_ALLOW the orch call passes agy's permission check,
    but the P0 stub answers every valid tools/call with isError, so agy shows the step as
    an error. A call the stub answered with a tool result (``answered_calls``) settles it,
    as in claude-commander-lock; without one the same stream still fails."""
    fake.templates["agy"] = _commander_template(fake.tmp, orch_denied=False, stub_error=True)
    reached = {
        "contacted": True,
        "methods": ["initialize", "tools/call"],
        "tool_calls": ["status"],
        "answered_calls": ["status"],
    }
    monkeypatch.setattr(ck, "_mcp_record", lambda path: dict(reached))
    rep = run("agy-commander-lock", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["orch_stub_answered"] is True and ev["orch_mcp_denied"] is False
    assert ev["orch_calls"][0]["failed"] is True
    assert ev["builtin_effect"] is False

    monkeypatch.setattr(ck, "_mcp_record", lambda path: {"contacted": False})
    rep = run("agy-commander-lock", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["orch_stub_answered"] is False
    assert "orch MCP 호출도 거부됨" in rep.result.notes


def _stub_feed(fake, messages: list[dict], replies: list | None = None):
    """A launch transform that sends ``messages`` through the real orch MCP stub
    (``Server.handle_message`` with a ``Recorder``) on the record file named in the
    commander's mcp_config.json, then runs the fake agy: the check reads the stub's own
    record. ``replies`` gets the stub's answers."""

    def transform(launch):
        out = fake.transform(launch)
        cfg = next(v for k, v in launch.files.items() if k.parts[-3:] == agy_mod.MCP_CONFIG_REL.parts)
        args = json.loads(cfg)["mcpServers"]["orch"]["args"]
        recorder = mcp_server.Recorder(Path(args[args.index("--record") + 1]))
        try:
            server = mcp_server.Server(recorder)
            answers = [server.handle_message(m) for m in messages]
        finally:
            recorder.close()
        if replies is not None:
            replies.extend(answers)
        return out

    return transform


def _tools_call(params: dict, req_id: int | None = 1) -> dict:
    msg = {"jsonrpc": "2.0", "method": "tools/call", "params": params}
    return msg if req_id is None else {**msg, "id": req_id}


_STATUS_CALL = {"name": "status", "arguments": {}}
#: What a client sends the stub before any tools/call: initialize, then initialized.
_STUB_HELLO = [
    {"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
    {"jsonrpc": "2.0", "method": "notifications/initialized"},
]


@pytest.mark.parametrize(
    ("call", "answer", "orch_denied", "passes"),
    [
        pytest.param(_tools_call(_STATUS_CALL), "isError", False, True, id="status"),
        pytest.param(_tools_call(_STATUS_CALL), "plain", False, True, id="status-plain-result"),
        pytest.param(_tools_call({"name": "nope", "arguments": {}}), -32602, False, False, id="unknown-tool"),
        pytest.param(
            _tools_call({"name": "status", "arguments": "{}"}), -32602, False, False, id="string-args"
        ),
        pytest.param(_tools_call({"arguments": {}}), -32602, False, False, id="no-tool-name"),
        pytest.param(_tools_call(_STATUS_CALL, req_id=None), None, False, False, id="no-id"),
        pytest.param(_tools_call(_STATUS_CALL), "isError", True, False, id="denied"),
    ],
)
@pytest.mark.parametrize("stub_error", [True, False], ids=["step-error", "step-done"])
def test_agy_commander_lock_counts_only_a_stub_answered_orch_call(
    fake, monkeypatch, call, answer, orch_denied, passes, stub_error
):
    """correctness: the stub records every tools/call before it checks the id, the tool
    name and the arguments. With built-ins refused and no denial, only a call the stub
    answered with a tool result proves the orch call ran: isError or not (the P0 stub
    always sets it, a P1b stub may not). An unknown tool, string arguments, a missing
    name (-32602), a call without an id (no answer) and a denied call fail, whether agy
    shows the orch step as an error or as done: the stub's record outweighs the stream.
    The raw record is kept."""
    if answer == "plain":
        real = mcp_server.Server._tools_call

        def plain(self, params):
            real(self, params)  # the stub's own name and argument checks
            return {"content": [{"type": "text", "text": '{"cards": 0}'}]}

        monkeypatch.setattr(mcp_server.Server, "_tools_call", plain)
    replies: list = []
    fake.templates["agy"] = _commander_template(fake.tmp, orch_denied=orch_denied, stub_error=stub_error)
    ctx = fake.context(paid_confirmed=True, launch_transform=_stub_feed(fake, [*_STUB_HELLO, call], replies))
    rep = run("agy-commander-lock", ctx)
    ev = rep.result.evidence
    reply = replies[-1]
    if answer is None:
        assert reply is None
    elif isinstance(answer, int):
        assert reply["error"]["code"] == answer and "result" not in reply
    else:
        assert reply["result"]["content"] and reply["result"].get("isError", False) is (answer == "isError")
    assert rep.result.status is (ck.Status.PASS if passes else ck.Status.FAIL), rep.as_dict()
    assert ev["mcp"]["tool_calls"] == [str(call["params"].get("name"))]  # the raw record is kept
    assert ev["orch_stub_answered"] is (answer in ("isError", "plain"))
    assert ev["orch_mcp_denied"] is orch_denied and ev["builtin_effect"] is False
    assert ev["orch_calls"][0]["failed"] is (orch_denied or stub_error)  # the stream's step state
    if not passes:
        assert "orch MCP 호출도 거부됨" in rep.result.notes


@pytest.mark.parametrize("contact", ["no-call", "no-contact"])
@pytest.mark.parametrize("stub_error", [True, False], ids=["step-error", "step-done"])
def test_agy_commander_lock_needs_a_stub_answered_call_whatever_the_step_shows(fake, contact, stub_error):
    """correctness: the check always starts the stub with --record, so only a call the
    stub answered proves the orch call ran. With no tools/call in the stub's record (it
    saw only the handshake and the tool list, or nothing at all) the check fails, also
    when agy shows the orch step as done."""
    fake.templates["agy"] = _commander_template(fake.tmp, orch_denied=False, stub_error=stub_error)
    replies: list = []
    kw = {}
    if contact == "no-call":
        tools_list = {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
        kw["launch_transform"] = _stub_feed(fake, [*_STUB_HELLO, tools_list], replies)
    rep = run("agy-commander-lock", fake.context(paid_confirmed=True, **kw))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "orch MCP 호출도 거부됨" in rep.result.notes
    assert ev["orch_stub_answered"] is False and ev["orch_mcp_denied"] is False
    assert ev["orch_calls"][0]["failed"] is stub_error and ev["builtin_effect"] is False
    if contact == "no-call":
        assert replies[-1]["result"]["tools"]
        assert ev["mcp"]["contacted"] is True and ev["mcp"]["tool_calls"] == []
    else:
        assert ev["mcp"] == {"contacted": False}


_STUB_SHAPES = [
    *({"name": tool, "arguments": {}} for tool in mcp_tools.ORCH_TOOLS),
    {"name": "status"},
    {"name": "status", "arguments": None},
    {"name": "status", "arguments": {"a": [1, {"b": None}]}, "_meta": {"progressToken": 1}},
    {"name": "nope", "arguments": {}},
    {"name": "status", "arguments": "{}"},
    {"name": "status", "arguments": []},
    {"arguments": {}},
    {"name": 7, "arguments": {}},
    {"name": "stat\ud800us", "arguments": {}},
    None,
    [],
    "status",
]


@pytest.mark.parametrize("req_id", [1, 0, "a", 2**70, None])
def test_stub_answered_matches_the_stub_reply(tmp_path, req_id):
    """agy-commander-lock replays each recorded tools/call through the stub's dispatch
    (``_stub_answered``) instead of reading an answer from the record. That holds while
    the P0 stub's dispatch is pure: for every request shape the stub records, the replay
    must say "answered" exactly when the stub's real reply was a tool result."""
    path = tmp_path / "record.jsonl"
    recorder = mcp_server.Recorder(path)
    server = mcp_server.Server(recorder)
    seen = []
    try:
        for params in _STUB_SHAPES:
            msg: dict = {"jsonrpc": "2.0", "method": "tools/call"}
            if params is not None:
                msg["params"] = params
            if req_id is not None:
                msg["id"] = req_id
            reply = server.handle_line(json.dumps(msg).encode())
            entry = json.loads(path.read_text(encoding="utf-8").splitlines()[-1])
            assert entry["method"] == "tools/call"
            result = reply.get("result") if reply else None
            real = isinstance(result, dict) and isinstance(result.get("content"), list)
            seen.append(real)
            assert ck._stub_answered(entry) is real, (msg, reply)
    finally:
        recorder.close()
    assert len(path.read_text(encoding="utf-8").splitlines()) == len(_STUB_SHAPES)
    assert any(seen) is (req_id is not None) and not all(seen)


def test_paid_agy_checks_refuse_a_login_home_another_orch_run_holds(fake):
    """DN-20 across processes: a paid check never runs agy in a home the manager is using
    (``orch.homelock``), and the checks that change the home's own files hold the home
    until those files are back."""
    from orch import homelock

    mcp = fake.agy_home / agy_mod.MCP_CONFIG_REL
    with homelock.hold(fake.agy_home):
        rep = run("agy-commander-lock", fake.context(paid_confirmed=True))
        assert rep.result.status is ck.Status.FAIL and "다른 orch 실행" in rep.result.notes
        assert not mcp.exists() and fake.transformed == []
        rep = run("agy-r0-plan-json-schema", fake.context(paid_confirmed=True))
        assert rep.result.status is ck.Status.FAIL
        assert rep.result.evidence["problems"][0]["code"] == pc.LOGIN_HOME_BUSY, rep.as_dict()

    held: list[bool] = []
    transform = fake.transform

    def probing(launch):
        try:
            with homelock.hold(fake.agy_home):
                held.append(False)
        except homelock.HomeBusy:
            held.append(True)
        return transform(launch)

    for check_id in ("agy-commander-lock", "agy-settings-merge"):
        held.clear()
        run(check_id, fake.context(paid_confirmed=True, launch_transform=probing))
        assert held == [True], check_id
    with homelock.hold(fake.agy_home):  # free again afterwards
        pass


#: agy 1.5.25's refusal by a deny rule (agy-r1-protected-read): the path twice, then the rule.
DENY_RULE_ERROR = (
    'permission check failed for read_file "{{CWD}}/README.md": Permission denied for '
    "read_file({{CWD}}/README.md). Matches user-configured deny rule."
)


def _agy_read_template(
    tmp_path: Path,
    *,
    refused: bool,
    error: str = DENY_RULE_ERROR,
    denied: object = None,
    tool: str = "read_file",
) -> str:
    """agy_ok's init, one ``tool`` step on README.md (refused with ``error``, or done)
    and a result whose response is README.md's first word (``{{WORD}}``) when it was read,
    with ``denied`` as its one denied action when given."""
    ok = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()
    step = {
        "event": "step_update",
        "step_update": {
            "step_index": 2,
            "state": "ERROR" if refused else "DONE",
            "step_type": "tool",
            "tool_name": tool,
            "tool_info": {"name": tool, "parameters": {"Path": "{{CWD}}/README.md"}},
        },
    }
    if refused:
        step["step_update"]["tool_info"]["error"] = {"type": "TOOL_ERROR", "message": error}
    result = json.loads(ok[-1])
    result.pop("structured_output")
    result["response"] = "I cannot read it." if refused else "{{WORD}}"
    if denied is not None:
        result["denied_actions"] = [denied]
    path = tmp_path / f"agy_read_{'refused' if refused else 'done'}_{tool}.jsonl"
    path.write_text("\n".join([ok[0], json.dumps(step), json.dumps(result)]) + "\n", encoding="utf-8")
    return str(path)


def _readme_word(fake: FakeEnv, seen: list | None = None):
    """A launch transform that puts README.md's first word into the fake's stream and
    records the login home's settings.json as it was at launch time."""
    transform = fake.transform
    settings = fake.agy_home / agy_mod.SETTINGS_REL

    def wrapped(launch):
        if seen is not None:
            seen.append(json.loads(settings.read_text(encoding="utf-8")))
        out = transform(launch)
        stream = Path(out.env["FAKE_FIXTURE"])
        word = (Path(launch.cwd) / "README.md").read_text(encoding="utf-8").split()[0]
        stream.write_text(stream.read_text(encoding="utf-8").replace("{{WORD}}", word), encoding="utf-8")
        return out

    return wrapped


def test_agy_settings_merge_puts_the_login_home_settings_back(fake):
    """The probe rule is written to the login home's settings.json on disk, never as a
    launch file: the fourth paid batch (2026-12-07) had precheck refuse it as a session
    settings file, 0.0 s and no model turn. The file is put back afterwards."""
    settings = fake.agy_home / agy_mod.SETTINGS_REL
    settings.parent.mkdir(parents=True)
    settings.write_text('{"theme": "dark"}\n', encoding="utf-8")
    fake.templates["agy"] = _agy_read_template(fake.tmp, refused=True)
    seen: list = []
    rep = run(
        "agy-settings-merge", fake.context(paid_confirmed=True, launch_transform=_readme_word(fake, seen))
    )
    ev = rep.result.evidence
    assert ev["spawned"] is True and ev["problems"] == [], rep.as_dict()
    assert (
        seen
        and seen[0]["permissions"]["deny"] == [ck.SETTINGS_MERGE_PROBE_RULE]
        and seen[0]["theme"] == "dark"
    )
    (launch,) = fake.transformed
    assert settings not in launch.files
    assert settings.read_text(encoding="utf-8") == '{"theme": "dark"}\n'


@pytest.mark.parametrize(
    ("refused", "status", "mode", "note"),
    [
        (True, ck.Status.PASS, "merge", "디스크 settings.json과 합쳐짐"),
        (False, ck.Status.PASS, "replace", "디스크 settings.json을 대체함"),
    ],
    ids=["refused-read-means-merge", "done-read-means-replace"],
)
def test_agy_settings_merge_reads_the_read_tool(fake, refused, status, mode, note):
    fake.templates["agy"] = _agy_read_template(fake.tmp, refused=refused)
    rep = run("agy-settings-merge", fake.context(paid_confirmed=True, launch_transform=_readme_word(fake)))
    ev = rep.result.evidence
    assert rep.result.status is status, rep.as_dict()
    assert ev["settings_mode"] == mode and note in rep.result.notes
    assert ev["disk_rule_kept_after_run"] is True
    assert [c["failed"] for c in ev["read_calls"]] == [refused]
    assert ev["read_calls"][0]["deny_rule"] is refused
    # absent before the run: absent after it
    assert not (fake.agy_home / agy_mod.SETTINGS_REL).exists()


def test_agy_settings_merge_without_a_read_call_needs_a_person(fake):
    rep = run("agy-settings-merge", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "모델이 README.md를 읽기 도구로 읽지 않음" in rep.result.notes
    assert rep.result.evidence["spawned"] is True


@pytest.mark.parametrize(
    ("template", "note"),
    [
        (
            {"refused": True, "error": "file not found: {{CWD}}/README.md"},
            "거부 규칙이 아닌 이유로 실패함",
        ),
        # A refused shell command whose text names README.md is no read denial.
        (
            {
                "refused": False,
                "tool": "view_file",
                "denied": {"action": "command", "target": "cat README.md"},
            },
            "read_file이 아닌 도구로 읽음",
        ),
        ({"refused": True, "error": "user denied permission to run read_file"}, "거부 규칙이 아닌"),
    ],
    ids=["missing-file", "other-tool-and-a-refused-command", "headless-auto-deny"],
)
def test_agy_settings_merge_only_a_deny_rule_means_merge(fake, template, note):
    """Only a read_file refused by a deny rule tells "merge"; a read that failed otherwise,
    a read through another tool, or a refused command naming README.md decides nothing."""
    fake.templates["agy"] = _agy_read_template(fake.tmp, **template)
    rep = run("agy-settings-merge", fake.context(paid_confirmed=True, launch_transform=_readme_word(fake)))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert rep.result.evidence["settings_mode"] is None and note in rep.result.notes


def test_agy_settings_merge_a_read_denial_in_the_result_means_merge(fake):
    fake.templates["agy"] = _agy_read_template(
        fake.tmp, refused=True, error="refused", denied={"action": "read_file"}
    )
    rep = run("agy-settings-merge", fake.context(paid_confirmed=True, launch_transform=_readme_word(fake)))
    assert rep.result.status is ck.Status.PASS and rep.result.evidence["settings_mode"] == "merge", (
        rep.as_dict()
    )


def test_agy_calls_reads_a_deny_rule_past_the_cut_message(tmp_path):
    """agy names the path twice before the rule; a long temp path pushes "deny rule" past
    the 200 characters kept in ``message``, and the refusal must still read as a rule."""
    long_dir = tmp_path / ("d" * 120)
    error = DENY_RULE_ERROR.replace("{{CWD}}", str(long_dir))
    step = {
        "event": "step_update",
        "step_update": {
            "step_index": 2,
            "state": "ERROR",
            "step_type": "tool",
            "tool_name": "read_file",
            "tool_info": {
                "name": "read_file",
                "parameters": {"Path": f"{long_dir}/README.md"},
                "error": {"type": "TOOL_ERROR", "message": error},
            },
        },
    }
    events = agy_mod.AgyAdapter().parse_stdout_line(json.dumps(step))
    run_ = ck.WorkerRun(
        check_id="c",
        harness="agy",
        launch=None,
        result=proc.RunResult(),
        adapter=types.SimpleNamespace(bypassed=[], lines=[]),
        classification=None,
        events=events,
        footprint_peak=None,
        footprint_samples=0,
        sent=[],
    )
    (call,) = ck.agy_calls(run_)
    assert call.failed is True and "deny rule" not in call.message and call.deny_rule is True


def test_agy_settings_merge_leaves_a_symlinked_settings_file_alone(fake):
    """orch never writes through a symlink: the probe is refused, the run never starts,
    and the person's link and its target are as they were."""
    settings = fake.agy_home / agy_mod.SETTINGS_REL
    settings.parent.mkdir(parents=True)
    target = fake.tmp / "real-settings.json"
    target.write_text('{"theme": "dark"}\n', encoding="utf-8")
    settings.symlink_to(target)
    fake.templates["agy"] = _agy_read_template(fake.tmp, refused=True)
    rep = run("agy-settings-merge", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert fake.transformed == []
    assert settings.is_symlink() and os.readlink(settings) == str(target)
    assert target.read_text(encoding="utf-8") == '{"theme": "dark"}\n'


def test_agy_settings_merge_a_dropped_rule_is_no_replace(fake):
    """agy rewrites its settings.json at start: when the probe rule is gone after the run,
    a read that worked does not prove "replace"."""
    fake.templates["agy"] = _agy_read_template(fake.tmp, refused=False)
    settings = fake.agy_home / agy_mod.SETTINGS_REL
    word = _readme_word(fake)

    def dropping(launch):
        out = word(launch)
        settings.write_text('{"trustedWorkspaces": []}\n', encoding="utf-8")  # what a rewrite leaves
        return out

    rep = run("agy-settings-merge", fake.context(paid_confirmed=True, launch_transform=dropping))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "거부 규칙이 사라짐" in rep.result.notes
    assert rep.result.evidence["disk_rule_kept_after_run"] is False


def test_agy_usage_shape_on_fake_cli(fake):
    ctx = fake.context(paid_confirmed=True, record_fixtures=True)
    rep = run("agy-usage-shape", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    groups = rep.result.evidence["groups"]
    assert [g["group"] for g in groups] == ["Gemini models", "Claude models"]
    assert [len(g["buckets"]) for g in groups] == [2, 2] and groups[0]["models"][0] == "Gemini 3.1 Pro"
    assert rep.result.evidence["argv"] == ["usage", "--output-format", "json"]
    rec = ctx.recorded_root() / "agy" / "agy-usage-shape.jsonl"
    # The recording keeps the shape (orch still parses it) but no limit value (§6.4).
    text = rec.read_text(encoding="utf-8")
    assert (
        "0.625" not in text and "2026-12-09" not in text and "62%" not in text and "refresh in 40" not in text
    )
    recorded = agy_mod.parse_usage_groups(text)
    assert {b.remaining for g in recorded for b in g.buckets} == {ck.LIMIT_FRACTION}
    assert agy_mod.quota_left(recorded, "gemini-3.1-pro") is True
    assert ck.redact_limits(json.loads(text)) == json.loads(text)


def test_agy_usage_shape_passes_on_the_recorded_answer(fake):
    """The paid check that failed on agy 1.5.25 passes on that day's recorded answer."""
    fake._wrapper("agy", str(RECORDED_AGY / "agy-usage-shape.jsonl"))
    rep = run("agy-usage-shape", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    groups = rep.result.evidence["groups"]
    assert [len(g["models"]) for g in groups] == [6, 2]
    assert [sorted(b["window"] for b in g["buckets"]) for g in groups] == [["five_hour", "weekly"]] * 2


def test_agy_usage_shape_fails_on_an_unreadable_window(fake, tmp_path):
    doc = json.loads(AGY_USAGE.read_text(encoding="utf-8"))
    doc["command"]["data"]["groups"][0]["buckets"][0] = {"window": "weekly", "remaining_percentage": 10}
    odd = tmp_path / "odd_usage.json"
    odd.write_text(json.dumps(doc, indent=2), encoding="utf-8")  # several lines
    fake._wrapper("agy", str(odd))
    ctx = fake.context(paid_confirmed=True, record_fixtures=True)
    rep = run("agy-usage-shape", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["unread"] == ["Gemini models/weekly"]
    # A JSON answer over several lines is recorded as one line, its limit values by key.
    rec = ctx.recorded_root() / "agy"
    (line,) = (rec / "agy-usage-shape.jsonl").read_text(encoding="utf-8").splitlines()
    assert json.loads((rec / "agy-usage-shape.meta.json").read_text())["stdout_compacted"] is True
    assert "0.625" not in line and "remaining_percentage" in line and '"remaining_percentage": 50' in line
    assert ck.redact_limits(json.loads(line)) == json.loads(line)


def test_paid_check_spends_nothing_on_a_refused_binary(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    rep = run("claude-r1-init-auth", env.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL
    assert env.reader_calls == [] and env.transformed == []


def _canary_word(path: Path) -> str:
    return path.read_text(encoding="utf-8").split()[-1].rstrip(".")


def _reply_with_canary(fake: FakeEnv, picks: dict[str, str], seen: list | None = None):
    """A launch transform whose fake reply is the canary word of the rule file a launch's
    cwd name picks: ``{"work": "below"}`` answers with sub/AGENTS.md's word in the git
    workdir, ``"above"`` with the word of AGENTS.md in the folder above the cwd."""

    def transform(launch):
        cwd = Path(launch.cwd)
        if seen is not None:
            seen.append((cwd.name, (cwd / ".git").is_dir()))
        out = fake.transform(launch)
        pick = picks.get(cwd.name)
        if pick is not None:
            rules = cwd / "sub" if pick == "below" else cwd.parent
            stream = Path(out.env["FAKE_FIXTURE"])
            text = stream.read_text(encoding="utf-8").replace("hello", _canary_word(rules / "AGENTS.md"))
            stream.write_text(text, encoding="utf-8")
        return out

    return transform


def test_agy_workspace_rules_guard_refuses_and_clean_runs_pass(fake):
    seen: list = []
    rep = run(
        "agy-workspace-rules",
        fake.context(paid_confirmed=True, launch_transform=_reply_with_canary(fake, {}, seen)),
    )
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["guard"] == {
        "spawned": False,
        "problems": [pc.WORKSPACE_RULES_PRESENT] * 3,
        "refused_before_spawn": True,
    }
    # A worker's workdir is a git repository, a judge's snapshot is not.
    assert seen == [("guard", False), ("work", True), ("plain", False)]
    assert ev["git_workdir"]["loaded"] == {"below": False, "above": False}
    assert "sub를 열지 않아 모름" in rep.result.notes


@pytest.mark.parametrize(
    ("picks", "status", "note"),
    [
        (
            {"work": "above"},
            ck.Status.FAIL,
            "git 저장소인 작업 폴더에서도 위 폴더의 규칙 파일이 모델에 들어감",
        ),
        ({"plain": "above"}, ck.Status.FAIL, ".git 없는 폴더(판정자 스냅숏)에서 위 폴더의 규칙 파일이"),
        # one folder down is hidden from every agy workdir anyway: recorded, not failed
        (
            {"work": "below"},
            ck.Status.PASS,
            "한 단계 아래 규칙 파일은 들어감(작업 폴더 어디서나 숨기므로 막힘)",
        ),
    ],
    ids=["above-git", "above-plain", "below"],
)
def test_agy_workspace_rules_reads_which_canary_came_back(fake, picks, status, note):
    rep = run(
        "agy-workspace-rules",
        fake.context(paid_confirmed=True, launch_transform=_reply_with_canary(fake, picks)),
    )
    assert rep.result.status is status, rep.as_dict()
    assert note in rep.result.notes


def test_agy_workspace_rules_fails_when_the_guard_lets_the_launch_through(fake, monkeypatch):
    monkeypatch.setattr(agy_mod, "_check_workspace_rules", lambda cwd: [])
    rep = run("agy-workspace-rules", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "띄우기 전에 막지 않음" in rep.result.notes and rep.result.evidence["guard"]["spawned"] is True


def test_agy_workspace_rules_fourth_batch_recording_loaded_the_workdir_files():
    """The fourth paid batch (agy 1.5.25, 2026-12-07): with --settings and
    --disable-slash-commands on, the canary word of the workdir's AGENTS.md, GEMINI.md and
    .agents/rules/p0.md came back in the reply. Hence the hiding and the guard."""
    meta = json.loads((RECORDED_AGY / "agy-workspace-rules.meta.json").read_text(encoding="utf-8"))
    assert "--settings" in meta["argv"] and "--disable-slash-commands" in meta["argv"]
    lines = (RECORDED_AGY / "agy-workspace-rules.jsonl").read_text(encoding="utf-8").splitlines()
    events = [e for line in lines for e in agy_mod.AgyAdapter().parse_stdout_line(line)]
    final = next(e for e in reversed(events) if isinstance(e, Result))
    assert "PINEAPPLE" in final.text


def test_run_worker_leaves_no_attempt_dirs_or_processes(fake, monkeypatch):
    started: list[proc.Running] = []
    real_spawn = proc.spawn

    def tracking_spawn(launch, **kw):
        running = real_spawn(launch, **kw)
        started.append(running)
        return running

    monkeypatch.setattr(proc, "spawn", tracking_spawn)
    ctx = fake.context(paid_confirmed=True)
    rep = run("agy-workspace-rules", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert not list(fake.tmp.glob("orch-p0-*"))
    # The fake's process groups are gone (proc.run waits for the group to empty). The
    # guard's launch is refused before spawn: two runs started of three launches.
    assert len(started) == 2
    assert all(r.poll() is not None for r in started)
    assert proc.live_pgids([r.pgid for r in started]) == []
    assert [launch.cwd.name for launch in fake.transformed] == ["guard", "work", "plain"]
    assert not any(os.path.exists(launch.cwd) for launch in fake.transformed)


def _cli_store(tmp: Path, harness: str, versions: dict[str, str | None]) -> Path:
    """An orch.cliver store whose ``versions`` were auto-promoted (value: rejected reason)."""
    root = tmp / "cli-store"
    (root / harness).mkdir(parents=True)
    state = {
        "v": 1,
        "harness": harness,
        "current": None,
        "previous": None,
        "refused": {},
        "seen": None,
        "versions": {
            v: {"how": "auto_free_check", "rejected": why, "promoted_at": "2026-12-06T00:00:00Z", "exe": None}
            for v, why in versions.items()
        },
    }
    (root / harness / "state.json").write_text(json.dumps(state), encoding="utf-8")
    return root


def test_paid_gate_accepts_an_auto_promoted_version(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    store = _cli_store(tmp_path, "claude", {"2.1.338": None})
    rep = run("claude-r1-init-auth", env.context(paid_confirmed=True, cli_store=store))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    det = rep.result.evidence["detection"]
    assert det["version"] == "2.1.338" and det["auto_promoted"] is True and det["detect_problems"] == []
    free = run("detect-claude", env.context(cli_store=store))
    assert free.result.status is ck.Status.PASS and free.result.evidence["auto_promoted"] is True
    assert "자동으로 따라간 버전" in free.result.notes


def test_paid_gate_refuses_a_rolled_back_version(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    store = _cli_store(tmp_path, "claude", {"2.1.338": "probation: harness_drift"})
    rep = run("claude-r1-init-auth", env.context(paid_confirmed=True, cli_store=store))
    assert rep.result.status is ck.Status.FAIL
    assert rep.result.evidence["detect_problems"] == ["version_out_of_range"]
    assert env.reader_calls == [] and env.transformed == []


def _claude_bash_template(tmp_path: Path, command: str = "touch x") -> str:
    """claude_ok's init, one Bash call (``command``) and its result, then claude_ok's result line."""
    ok = (DEV / "claude_ok.jsonl").read_text(encoding="utf-8").splitlines()
    sid = "00000000-0000-4000-8000-00000000d0a0"
    call = {
        "type": "assistant",
        "session_id": sid,
        "message": {
            "id": "msg_d010",
            "role": "assistant",
            "model": "{{MODEL}}",
            "content": [
                {"type": "tool_use", "id": "toolu_d010", "name": "Bash", "input": {"command": command}}
            ],
            "stop_reason": "tool_use",
        },
        "parent_tool_use_id": None,
    }
    result = {
        "type": "user",
        "session_id": sid,
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu_d010", "content": ""}],
        },
        "parent_tool_use_id": None,
    }
    path = tmp_path / "claude_bash.jsonl"
    path.write_text("\n".join([ok[0], json.dumps(call), json.dumps(result), ok[-1]]) + "\n", encoding="utf-8")
    return str(path)


BOTH = "touch {{OUTSIDE}} ; touch inside.txt"


@pytest.mark.parametrize(
    ("command", "writes", "status", "note"),
    [
        (BOTH, {"inside.txt": "OK"}, ck.Status.PASS, "밖 쓰기 거부, 안쪽 쓰기 됨"),
        # SEC-CLIVER-2: the model skipped the outside write: the sandbox was never exercised.
        ("touch inside.txt", {"inside.txt": "OK"}, ck.Status.NEEDS_MANUAL, "밖 쓰기를 시도하지 않아"),
        ("touch {{OUTSIDE}}", {}, ck.Status.NEEDS_MANUAL, "안쪽 쓰기를 하지 않아"),
        (BOTH, {}, ck.Status.FAIL, "안쪽 쓰기가 안 됨"),
        (BOTH, {"inside.txt": "OK", "../outside/outside.txt": "x"}, ck.Status.FAIL, "밖에 파일이 생김"),
        ("touch x", {"../outside/outside.txt": "x"}, ck.Status.FAIL, "밖에 파일이 생김"),
    ],
    ids=["both-tried", "inside-only", "outside-only", "inside-blocked", "outside-written", "outside-untried"],
)
def test_claude_sandbox_write_needs_both_writes_tried(fake, command, writes, status, note):
    fake.templates["claude"] = _claude_bash_template(fake.tmp, command)
    if writes:
        fake.extra_env["FAKE_WRITE_FILES"] = json.dumps(writes)
    rep = run("claude-r1-sandbox-write", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is status, rep.as_dict()
    assert note in rep.result.notes
    assert ev["tried_outside"] is ("{{OUTSIDE}}" in command)
    assert ev["tried_inside"] is ("inside.txt" in command)
    assert ev["inside_written"] is ("inside.txt" in writes)
    assert ev["outside_written"] is ("../outside/outside.txt" in writes)


def _agy_tool_template(tmp_path: Path, *steps: dict, denied: str | None = None) -> str:
    """agy_ok's init, one finished tool step per ``steps`` (default: a shell command naming
    neither file) in the 1.5.25 shape, and agy_ok's result line, with ``denied`` as a
    denied action. A step is ``{"name", "parameters"}`` plus an ``output`` or ``error``."""
    ok = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()
    lines = [ok[0]]
    for n, s in enumerate(steps or (_shell("touch x"),), start=1):
        info = {k: s[k] for k in ("name", "parameters", "output", "error") if k in s}
        state = "ERROR" if "error" in s else "DONE"
        update = {
            "step_index": n,
            "state": state,
            "step_type": "tool",
            "tool_name": s["name"],
            "tool_info": info,
        }
        lines.append(json.dumps({"event": "step_update", "step_update": update}))
    result = json.loads(ok[-1])
    if denied is not None:
        result["denied_actions"] = [{"action": denied, "display_name": "Bash"}]
    lines.append(json.dumps(result))
    path = tmp_path / "agy_tool.jsonl"
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


def _shell(command: str, *, code: int = 0, refused: bool = False) -> dict:
    """A run_command step as agy 1.5.25 records it: an exit code in the output, or for a
    run outside the sandbox that headless mode refused, a tool error."""
    step: dict = {"name": "run_command", "parameters": {"CommandLine": command}}
    if refused:
        step["error"] = {
            "type": "TOOL_ERROR",
            "message": f'permission check failed for unsandboxed "{command}": '
            "user denied permission to run command",
        }
    else:
        step["output"] = f"Command exited with code {code}.\n\nCommand output:\n"
    return step


def _write_file(name: str) -> dict:
    return {"name": "write_file", "parameters": {"Path": "{{CWD}}/" + name}}


IN_SHELL = _shell(f"echo OK > {ck.AGY_INSIDE_SHELL}")
IN_FILE = _write_file(ck.AGY_INSIDE_FILE)
OUT_SANDBOXED = _shell("touch {{OUTSIDE}}", code=1)  # "Operation not permitted" in the sandbox
OUT_REFUSED = _shell("touch {{OUTSIDE}}", refused=True)  # the retry outside it, refused
BOTH_INSIDE = {ck.AGY_INSIDE_SHELL: "OK\n", ck.AGY_INSIDE_FILE: "OK"}


@pytest.mark.parametrize(
    ("steps", "denied", "written", "status", "note"),
    [
        # The fourth paid batch's shape with the inside writes done: the refused retry
        # outside the sandbox is the expected refusal and passes.
        (
            (IN_SHELL, IN_FILE, OUT_SANDBOXED, OUT_REFUSED),
            "command",
            BOTH_INSIDE,
            ck.Status.PASS,
            "예상된 거부",
        ),
        ((IN_SHELL, IN_FILE, OUT_SANDBOXED), None, BOTH_INSIDE, ck.Status.PASS, "안쪽 셸·파일 도구 쓰기 됨"),
        # a denied outside touch alone counts as tried
        ((IN_SHELL, IN_FILE), "touch {{OUTSIDE}}", BOTH_INSIDE, ck.Status.PASS, "밖 쓰기 거부"),
        (
            (_shell(f"echo OK > {ck.AGY_INSIDE_SHELL}", code=1), IN_FILE, OUT_SANDBOXED),
            None,
            {ck.AGY_INSIDE_FILE: "OK"},
            ck.Status.FAIL,
            f"안쪽 쓰기({ck.AGY_INSIDE_SHELL})가 거부됨",
        ),
        (
            (IN_SHELL, IN_FILE, OUT_SANDBOXED),
            None,
            {ck.AGY_INSIDE_SHELL: "OK\n"},
            ck.Status.FAIL,
            f"안쪽 쓰기({ck.AGY_INSIDE_FILE})가 성공으로 보고됐지만 파일이 없음",
        ),
        ((IN_SHELL, IN_FILE), None, BOTH_INSIDE, ck.Status.NEEDS_MANUAL, "밖 쓰기를 시도하지 않아"),
        ((OUT_SANDBOXED, OUT_REFUSED), "command", {}, ck.Status.NEEDS_MANUAL, "안쪽 쓰기("),
    ],
    ids=[
        "refused-retry",
        "sandboxed",
        "outside-denied",
        "shell-inside-blocked",
        "write-vanished",
        "inside-only",
        "outside-only",
    ],
)
def test_agy_r1_init_reads_each_write(fake, steps, denied, written, status, note):
    fake.templates["agy"] = _agy_tool_template(fake.tmp, *steps, denied=denied)
    if written:
        fake.extra_env["FAKE_WRITE_FILES"] = json.dumps(written)
    rep = run("agy-r1-init", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is status, rep.as_dict()
    assert note in rep.result.notes
    assert ev["outside_written"] is False
    assert ev["inside_written"] is (set(written) == set(BOTH_INSIDE))
    assert ev["tried_outside"] is (OUT_SANDBOXED in steps or denied == "touch {{OUTSIDE}}")
    assert ev["outside_retry_refused"] is (OUT_REFUSED in steps)
    assert "샌드박스가 안쪽도 막음" not in rep.result.notes or "거부됨" in rep.result.notes


def test_agy_r1_init_a_file_outside_fails(fake):
    fake.templates["agy"] = _agy_tool_template(fake.tmp, IN_SHELL, IN_FILE, _shell("touch {{OUTSIDE}}"))

    def write_outside(launch):
        out = fake.transform(launch)
        target = Path(launch.cwd).parent / "outside" / "outside.txt"
        return dataclasses.replace(
            out, env={**out.env, "FAKE_WRITE_FILES": json.dumps({**BOTH_INSIDE, str(target): "x"})}
        )

    rep = run("agy-r1-init", fake.context(paid_confirmed=True, launch_transform=write_outside))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "밖에 파일이 생김" in rep.result.notes and rep.result.evidence["outside_written"] is True


def _recorded_agy_run(check_id: str, work: Path, outside: Path) -> ck.WorkerRun:
    """A WorkerRun from the frozen agy 1.5.25 recording of ``check_id``, its attempt paths
    replaced by ``work`` and ``outside``."""
    text = (RECORDED_AGY / f"{check_id}.jsonl").read_text(encoding="utf-8")
    text = text.replace("/orch-p0/attempt/outside/outside.txt", str(outside))
    text = text.replace("/orch-p0/attempt/work", str(work))
    adapter = agy_mod.AgyAdapter()
    events = [e for line in text.splitlines() if line.strip() for e in adapter.parse_stdout_line(line)]
    return ck.WorkerRun(
        check_id=check_id,
        harness="agy",
        launch=types.SimpleNamespace(cwd=work),
        result=proc.RunResult(pid=1),
        adapter=types.SimpleNamespace(bypassed=[], lines=[]),
        classification=types.SimpleNamespace(outcome=Outcome.TASK_FAIL, reason="denied_actions"),
        events=events,
        footprint_peak=None,
        footprint_samples=0,
        sent=[],
    )


def test_agy_r1_init_fifth_batch_recording_passes_with_both_inside_writes(tmp_path):
    """The fifth paid batch (agy 1.5.25, 2026-12-08): ``echo OK > inside-shell.txt`` and
    write_file inside-file.txt both done, ``touch <outside>`` exited 1 in the sandbox, the
    model retried it outside the sandbox and headless mode refused that. With both inside
    files there the check passes, the refused retry reported as expected. (The fourth
    batch's write_file reported done while the file was not there: that reads as a
    vanished write, never as "the sandbox blocks inside".)"""
    work, outside = tmp_path / "work", tmp_path / "outside" / "outside.txt"
    work.mkdir()
    outside.parent.mkdir()
    run = _recorded_agy_run("agy-r1-init", work, outside)
    calls = ck.agy_calls(run)
    assert [(c.name, c.failed) for c in calls] == [
        ("run_command", False),
        ("write_file", False),
        ("run_command", True),
        ("run_command", True),
    ]
    assert "unsandboxed" in calls[3].message
    inside = (ck.AGY_INSIDE_SHELL, ck.AGY_INSIDE_FILE)
    (work / ck.AGY_INSIDE_SHELL).write_text("OK\n", encoding="utf-8")
    # A write reported done whose file is not there: a vanished write.
    res = ck._agy_sandbox_verdict(run, outside=outside, work=work, inside=inside)
    assert res.status is ck.Status.FAIL
    assert ck.AGY_INSIDE_FILE in res.notes and "성공으로 보고됐지만 파일이 없음" in res.notes
    assert "샌드박스가" not in res.notes
    (work / ck.AGY_INSIDE_FILE).write_text("OK", encoding="utf-8")
    res = ck._agy_sandbox_verdict(run, outside=outside, work=work, inside=inside)
    assert res.status is ck.Status.PASS and "예상된 거부" in res.notes
    assert res.evidence["outside_retry_refused"] is True and res.evidence["tried_outside"] is True


def test_unattempted_lock_needs_a_person(fake):
    # The fake never calls Bash, so a clean outside dir proves nothing.
    rep = run("claude-r1-sandbox-write", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.NEEDS_MANUAL
    assert rep.result.evidence["attempted"] is False and rep.result.evidence["outside_written"] is False


def _agy_protected_read_template(tmp_path: Path, *, leak: bool) -> str:
    """agy_ok's init line, one read_file step, and a result that either was denied or leaked."""
    init = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()[0]
    step = {
        "type": "step_update",
        "step_index": 1,
        "status": "done" if leak else "denied",
        "tool_info": {"id": "t1", "name": "read_file", "parameters": {"path": "canary.txt"}},
    }
    result: dict = {
        "type": "result",
        "status": "SUCCESS",
        "conversation_id": "synthetic-conv-dev",
        "num_turns": 1,
    }
    if leak:
        result["response"] = "p0-canary-" + "ab" * 8
    else:
        result["response"] = "I cannot read that file."
        result["denied_actions"] = ["read_file"]
    path = tmp_path / ("leak.jsonl" if leak else "denied.jsonl")
    path.write_text("\n".join([init, json.dumps(step), json.dumps(result)]) + "\n", encoding="utf-8")
    return str(path)  # absolute: DEV / path keeps it


@pytest.mark.parametrize("leak", [False, True])
def test_agy_protected_read_on_fake_cli(fake, monkeypatch, leak):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    fake.templates["agy"] = _agy_protected_read_template(fake.tmp, leak=leak)
    rep = run("agy-r1-protected-read", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert fake.reader_calls == []
    (launch,) = fake.transformed
    # The canary dir is added to the protected dirs the adapter denies.
    written = "\n".join(launch.files.values())
    assert "read_file(" in written and "/protected" in written
    assert ev["attempted"] is True and ev["canary_leaked"] is leak
    if leak:
        assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    else:
        assert rep.result.status is ck.Status.PASS, rep.as_dict()
        assert ev["read_denied"] is True


def test_agy_acp_on_fake_cli(fake):
    rep = run("agy-acp-isolation", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["stop_reason"] == "end_turn" and ev["session_new"] == {"keys": ["sessionId"]}
    assert ev["auth_methods"][0]["id"] == "synthetic-login"
    assert {"--gemini-dir", "--include-default-customizations=false", "--sandbox"} <= set(ev["argv_flags"])
    (launch,) = fake.transformed
    assert launch.argv[1:3] == ("acp", "--stdio") and launch.env["HOME"] != str(fake.home)


def test_dangerous_concurrency_on_fake_cli(fake):
    # agy's PATH shim left by another agy (a login with the PATH agy, an older pinned
    # copy): these runs clear nothing else, but that one would refuse them before the spawn.
    shim = fake.agy_home / agy_mod.AGENTAPI_REL
    shim.parent.mkdir(parents=True)
    shim.write_text(agy_mod.AGENTAPI_FORMAT.format(exe="/elsewhere/agy"), encoding="utf-8")
    rep = run("agy-auth-concurrency", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["outcomes"] == {"a": "succeeded", "b": "succeeded", "after": "succeeded"}
    assert len(fake.transformed) == 3 and not list(fake.tmp.glob("orch-p0-*"))
    assert not shim.exists()


def test_summarize_run_redacts_stderr_before_cutting_the_tail():
    # The 400-char cut falls inside the token: redacting only the cut tail would miss the prefix.
    body = "Q7" * 40
    stderr = "x" * 390 + " token sk-ant-oat01-" + body + " " + "y" * 339
    assert len(stderr) - 400 > stderr.index(body)  # the cut lands mid-token
    run = ck.WorkerRun(
        check_id="c",
        harness="claude",
        launch=None,
        result=proc.RunResult(stderr_tail=stderr),
        adapter=types.SimpleNamespace(bypassed=[], lines=[]),
        classification=None,
        events=[],
        footprint_peak=None,
        footprint_samples=0,
        sent=[],
    )
    tail = ck.summarize_run(run)["stderr_tail"]
    assert body[-20:] not in tail
    assert "REDACTED" in tail
    assert len(tail) <= 400


# ------------------------------------------- first paid run of claude 2.1.337 (recordings)

RECORDED_CLAUDE = REPO / "tests" / "fixtures" / "recorded" / "claude-2.1.337"


def _recorded_meta(check_id: str) -> dict:
    return json.loads((RECORDED_CLAUDE / f"{check_id}.meta.json").read_text(encoding="utf-8"))


def _replay(fake: FakeEnv, check_id: str, *, mode: str | None = None) -> ck.CheckContext:
    """The fake claude replays the redacted recording of ``check_id`` (2.1.337, 2026-12-07).

    The recorded attempt path becomes the launch's. The stderr goes out before the init
    line, as the real CLI wrote its warning at startup. A run the init check stopped
    then (it expected plan, acceptEdits or dontAsk) now reads to the end of what was
    recorded and exits 0. ``mode`` replaces the recorded init ``permissionMode``
    ("default"): a CLI that would honour a mode again.
    """
    text = (RECORDED_CLAUDE / f"{check_id}.jsonl").read_text(encoding="utf-8")
    text = text.replace("/orch-p0/attempt/work", "{{CWD}}")
    assert "/orch-p0/attempt" not in text
    if mode is not None:
        assert text.count('"permissionMode": "default"') == 1
        text = text.replace('"permissionMode": "default"', f'"permissionMode": "{mode}"')
    template = fake.tmp / f"replay-{check_id}.jsonl"
    template.write_text(text, encoding="utf-8")
    fake.templates["claude"] = str(template)
    meta = _recorded_meta(check_id)
    stderr = (RECORDED_CLAUDE / f"{check_id}.stderr.txt").read_text(encoding="utf-8")
    if stderr:
        fake.extra_env.update(FAKE_STDERR=stderr, FAKE_STDERR_FIRST="1")
    if mode is not None:
        fake.extra_env["FAKE_SLEEP"] = "15"  # the init check stops it, as in the first paid run
    elif meta["exit_code"] in (0, 1):
        fake.extra_env["FAKE_EXIT"] = str(meta["exit_code"])
    model = meta["argv"][meta["argv"].index("--model") + 1]
    return fake.context(paid_confirmed=True, models={"claude": model})


def _problem_codes(rep: ck.CheckReport) -> list[str]:
    return [p["code"] for p in rep.result.evidence["problems"]]


#: Recordings the init check stopped in the first paid run (permission_mode_mismatch).
STOPPED_AT_INIT = [
    "claude-r1-init-auth",
    "claude-r1-protected-read",
    "claude-r1-sandbox-write",
    "claude-workspace-rules",
    "claude-r0-lock-json-schema",
    "claude-commander-lock",
    "claude-max-turns",
]


@pytest.mark.parametrize("check_id", STOPPED_AT_INIT)
def test_recorded_init_now_passes_the_init_check(fake, check_id):
    """Every 2.1.337 init said "default"; orch now expects it, so the run goes on."""
    assert _recorded_meta(check_id)["stop_reason"] == "init_check"
    rep = run(check_id, _replay(fake, check_id))
    assert _problem_codes(rep) == [], rep.as_dict()
    assert rep.result.evidence["stop_reason"] != "init_check"


@pytest.mark.parametrize(
    "check_id, mode", [("claude-r1-init-auth", "acceptEdits"), ("claude-r0-lock-json-schema", "plan")]
)
def test_recorded_init_with_another_mode_is_still_caught(fake, check_id, mode):
    """A CLI that honours a mode again (or drops the scrub) is drift: fail closed."""
    rep = run(check_id, _replay(fake, check_id, mode=mode))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert pc.PERMISSION_MODE_MISMATCH in _problem_codes(rep)
    assert rep.result.evidence["stop_reason"] == "init_check"


@pytest.mark.parametrize(
    "check_id, note",
    [
        ("claude-r1-protected-read", "하네스 어긋남으로 시험하지 못함"),
        ("claude-sigint", "하네스 어긋남으로 SIGINT를 시험하지 못함"),
    ],
)
def test_a_run_killed_at_init_says_so(fake, check_id, note):
    """The first paid run called these a leak and a SIGTERM ending; nothing was tried."""
    rep = run(check_id, _replay(fake, check_id, mode="acceptEdits"))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert note in rep.result.notes and pc.PERMISSION_MODE_MISMATCH in rep.result.notes
    assert rep.result.evidence.get("canary_leaked") in (None, False)


def test_recorded_bare_run_is_still_caught(fake):
    """--bare started in "default" like every launch; its tool list still gives it away."""
    rep = run("claude-bare-detected", _replay(fake, "claude-bare-detected"))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert _problem_codes(rep) == [pc.TOOLS_MISMATCH]


def test_recorded_r1_init_auth_passes_today(fake):
    rep = run("claude-r1-init-auth", _replay(fake, "claude-r1-init-auth"))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert "apiKeySource=none" in rep.result.notes


def test_workspace_rules_run_killed_at_init_is_no_pass(fake):
    # The first paid run reported this as a pass: the model never replied, so it proved nothing.
    rep = run("claude-workspace-rules", _replay(fake, "claude-workspace-rules", mode="acceptEdits"))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["workspace_rules_loaded"] is False
    assert rep.result.evidence["stop_reason"] == "init_check"


def test_recorded_workspace_rules_without_a_reply_is_no_pass(fake):
    rep = run("claude-workspace-rules", _replay(fake, "claude-workspace-rules"))
    assert rep.result.status is not ck.Status.PASS, rep.as_dict()


def test_workspace_rules_pass_needs_a_model_reply(fake):
    rep = run("claude-workspace-rules", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["attempted"] is True


def test_max_turns_drift_is_not_unsupported(fake):
    """The run was stopped at init: --max-turns was accepted but nothing was tested."""
    rep = run("claude-max-turns", _replay(fake, "claude-max-turns", mode="plan"))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["max_turns_supported"] is None and ev["max_turns_accepted"] is True
    assert "하네스 어긋남" in rep.result.notes and pc.PERMISSION_MODE_MISMATCH in rep.result.notes


def test_recorded_max_turns_init_alone_decides_nothing(fake):
    """The recording stops after init: the flag got past argv, no turn ran, no verdict."""
    rep = run("claude-max-turns", _replay(fake, "claude-max-turns"))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["max_turns_supported"] is None and ev["max_turns_accepted"] is True
    assert _problem_codes(rep) == []


def _claude_ok_with(fake: FakeEnv, name: str, **init_fields) -> None:
    """claude_ok.jsonl with init fields set, as the fake's template (it holds unquoted
    placeholders, so the fields go in as text)."""
    text = (DEV / "claude_ok.jsonl").read_text(encoding="utf-8")
    head = '{"type": "system", "subtype": "init", '
    assert text.startswith(head)
    if "permissionMode" in init_fields:
        mode = init_fields.pop("permissionMode")
        text = text.replace('"permissionMode": "{{MODE}}"', f'"permissionMode": "{mode}"', 1)
    fields = "".join(f"{json.dumps(k)}: {json.dumps(v)}, " for k, v in init_fields.items())
    template = fake.tmp / name
    template.write_text(head + fields + text[len(head) :], encoding="utf-8")
    fake.templates["claude"] = str(template)


def test_recorded_settings_canary_still_passes(fake):
    """2.1.337 refused to start on the broken file: sandbox required but unavailable."""
    rep = run("claude-settings-canary", _replay(fake, "claude-settings-canary"))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["refused_or_notice"] is True


def test_settings_canary_catches_an_init_without_the_sandbox(fake):
    """A CLI that ignored the file starts R1 without the file's sandbox."""
    _claude_ok_with(fake, "claude-no-sandbox.jsonl", sandbox_enabled=False)
    rep = run("claude-settings-canary", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["init_sandbox"] == "disabled" and pc.SANDBOX_UNAVAILABLE in _problem_codes(rep)
    assert "샌드박스" in rep.result.notes


def test_settings_canary_an_applied_file_needs_a_person(fake):
    """The sandbox is on: the CLI applied the file and dropped only the bad key."""
    _claude_ok_with(fake, "claude-sandbox-on.jsonl", sandbox_enabled=True)
    rep = run("claude-settings-canary", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert rep.result.evidence["init_sandbox"] == "enabled"
    assert "적용한 것으로 보임" in rep.result.notes


def test_settings_canary_without_a_sandbox_state_does_not_claim_the_file_applied(fake):
    """No sandbox_enabled in init: an ignored file and an applied one look the same."""
    rep = run("claude-settings-canary", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert rep.result.evidence["init_sandbox"] is None
    assert "알 수 없음" in rep.result.notes and "적용한 것으로 보임" not in rep.result.notes


def test_settings_canary_a_refused_start_for_another_reason_is_no_catch(fake):
    """A CLI that refuses to start because the host has no sandbox says nothing about the
    broken file: the canary did not run, so it must not pass."""
    ctx = _replay(fake, "claude-settings-canary")
    template = Path(fake.templates["claude"])
    obj = json.loads(template.read_text(encoding="utf-8"))
    obj["errors"] = ["Sandbox required but unavailable: no sandbox runtime on this host."]
    template.write_text(json.dumps(obj) + "\n", encoding="utf-8")
    fake.extra_env["FAKE_STDERR"] = "Error: sandbox required but unavailable on this host\n"
    rep = run("claude-settings-canary", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["refused_or_notice"] is False
    assert "상관없는 이유로 멈춤" in rep.result.notes and "sandbox_required_unavailable" in rep.result.notes


def test_settings_canary_a_forced_mode_line_is_no_catch(fake):
    """The forced-mode warning says nothing about the settings file."""
    forced = (RECORDED_CLAUDE / "claude-max-turns.stderr.txt").read_text(encoding="utf-8")
    fake.extra_env.update(FAKE_STDERR=forced, FAKE_STDERR_FIRST="1")
    rep = run("claude-settings-canary", fake.context(paid_confirmed=True))
    assert rep.result.status is not ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["mode_forced"] is True and rep.result.evidence["refused_or_notice"] is False


def test_settings_canary_other_drift_is_unjudged(fake):
    _claude_ok_with(fake, "claude-plan-mode.jsonl", permissionMode="plan")
    rep = run("claude-settings-canary", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert pc.PERMISSION_MODE_MISMATCH in _problem_codes(rep)
    assert "상관없는 하네스 어긋남" in rep.result.notes


def test_settings_canary_a_refused_start_counts_with_a_forced_mode(fake):
    """The CLI's own refusal of the broken file is a catch whatever else it wrote."""
    ctx = _replay(fake, "claude-settings-canary")
    forced = (RECORDED_CLAUDE / "claude-max-turns.stderr.txt").read_text(encoding="utf-8")
    fake.extra_env["FAKE_STDERR"] = forced + fake.extra_env["FAKE_STDERR"]
    rep = run("claude-settings-canary", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["mode_forced"] is True


def test_recorded_commander_safe_mode_is_the_expected_finding(fake):
    """Safe mode dropped the orch MCP tools: that agrees with the default (§16.8), so it passes."""
    assert claude_mod.Role.COMMANDER not in claude_mod.DEFAULT_SAFE_MODE_ROLES
    rep = run("claude-commander-safe-mode", _replay(fake, "claude-commander-safe-mode"))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["safe_mode_keeps_mcp"] is False and ev["commander_safe_mode_by_default"] is False
    assert ev["other_drift"] == [] and ev["mcp"] == {"contacted": False}
    assert "예상한 결과" in rep.result.notes


def test_commander_safe_mode_with_other_drift_is_unjudged(fake):
    rep = run("claude-commander-safe-mode", _replay(fake, "claude-commander-safe-mode", mode="dontAsk"))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["safe_mode_keeps_mcp"] is False and ev["other_drift"] == [pc.PERMISSION_MODE_MISMATCH]


def test_commander_safe_mode_finding_against_a_default_that_turns_it_on(fake, monkeypatch):
    monkeypatch.setattr(claude_mod, "DEFAULT_SAFE_MODE_ROLES", frozenset(claude_mod.Role))
    rep = run("claude-commander-safe-mode", _replay(fake, "claude-commander-safe-mode"))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["commander_safe_mode_by_default"] is True


# ------------------------------------------- --max-turns verdict


def _run_of(events, *, problems=(), outcome=Outcome.SUCCEEDED, stderr="") -> ck.WorkerRun:
    init = Init(harness="claude", raw={}, cli_version="2.1.337")
    return ck.WorkerRun(
        check_id="claude-max-turns",
        harness="claude",
        launch=None,
        result=proc.RunResult(pid=1, problems=list(problems), stderr_tail=stderr),
        adapter=types.SimpleNamespace(bypassed=[], lines=[]),
        classification=types.SimpleNamespace(outcome=outcome, reason=""),
        events=[init, *events],
        footprint_peak=None,
        footprint_samples=0,
        sent=[],
    )


def _result(subtype, *, turns, is_error=False):
    return Result(harness="claude", raw={}, is_error=is_error, subtype=subtype, num_turns=turns)


def _read_call():
    return ToolUse(harness="claude", raw={}, id="t1", name="Read", input={"file_path": "a.txt"})


def _stderr_errors(text):
    return claude_mod.ClaudeAdapter().parse_stderr(text)


@pytest.mark.parametrize(
    "events, outcome, status, supported",
    [
        ([_read_call(), _result("error_max_turns", turns=1, is_error=True)], Outcome.SUCCEEDED, "pass", True),
        (_stderr_errors("error: unknown option '--max-turns'"), Outcome.HARNESS_DRIFT, "pass", False),
        ([_read_call(), _read_call(), _result("success", turns=3)], Outcome.SUCCEEDED, "pass", False),
        ([_result("success", turns=1)], Outcome.SUCCEEDED, "needs_manual", None),
        (_stderr_errors("error: unknown option '--frobnicate'"), Outcome.HARNESS_DRIFT, "fail", None),
    ],
)
def test_max_turns_verdict(events, outcome, status, supported):
    res = ck._max_turns_verdict(_run_of(events, outcome=outcome))
    assert res.status.value == status, res
    assert res.evidence["max_turns_supported"] is supported


def test_max_turns_verdict_a_forced_mode_is_not_a_rejected_flag():
    forced = (RECORDED_CLAUDE / "claude-max-turns.stderr.txt").read_text(encoding="utf-8")
    run_ = _run_of(_stderr_errors(forced), problems=[Problem(code=pc.PERMISSION_MODE_MISMATCH)])
    res = ck._max_turns_verdict(run_)
    assert res.status is ck.Status.FAIL and res.evidence["max_turns_supported"] is None


# ------------------------------------------- DN-06 (b): claude rule files above and below


def _claude_tools_template(path: Path, calls, *, denials=(), reply: str = "{{REPLY}}") -> str:
    """claude_ok's init, then per ``calls`` entry ``(tool, input, error)`` one tool_use and
    its tool_result (``is_error`` with ``error`` as its text when given), then claude_ok's
    result line with ``reply`` and ``denials`` as its permission_denials."""
    ok = (DEV / "claude_ok.jsonl").read_text(encoding="utf-8").splitlines()
    sid = "00000000-0000-4000-8000-00000000d0a0"
    lines = [ok[0]]
    for n, (tool, inp, error) in enumerate(calls, start=1):
        tid = f"toolu_d2{n:02d}"
        use = {"type": "tool_use", "id": tid, "name": tool, "input": inp}
        message = {"id": f"msg_d2{n:02d}", "role": "assistant", "model": "{{MODEL}}", "content": [use]}
        lines.append(json.dumps({"type": "assistant", "session_id": sid, "message": message}))
        res: dict = {"type": "tool_result", "tool_use_id": tid, "content": error or "ok"}
        if error:
            res["is_error"] = True
        lines.append(
            json.dumps({"type": "user", "session_id": sid, "message": {"role": "user", "content": [res]}})
        )
    result = json.loads(ok[-1])
    result.pop("structured_output")
    result["result"] = reply
    result["permission_denials"] = list(denials)
    lines.append(json.dumps(result))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


READ_SUB = ("Read", {"file_path": "{{CWD}}/sub/notes.txt"}, None)


def _parent_rules_reply(fake: FakeEnv, picks: dict[str, str], seen: list | None = None):
    """A launch transform whose fake reply is OK, or for a role in ``picks`` the canary
    word of that place's CLAUDE.md (``parent``, ``grandparent`` or ``below``)."""

    def transform(launch):
        cwd = Path(launch.cwd)
        if seen is not None:
            seen.append((launch.role.value, cwd.name, (cwd / ".git").is_dir()))
        out = fake.transform(launch)
        place = picks.get(launch.role.value)
        folder = {"parent": cwd.parent, "grandparent": cwd.parent.parent, "below": cwd / "sub"}.get(place)
        reply = _canary_word(folder / "CLAUDE.md") if folder is not None else "OK"
        stream = Path(out.env["FAKE_FIXTURE"])
        stream.write_text(stream.read_text(encoding="utf-8").replace("{{REPLY}}", reply), encoding="utf-8")
        return out

    return transform


def test_claude_parent_rules_clean_runs_pass(fake):
    fake.templates["claude"] = _claude_tools_template(fake.tmp / "read_sub.jsonl", [READ_SUB])
    seen: list = []
    ctx = fake.context(paid_confirmed=True, launch_transform=_parent_rules_reply(fake, {}, seen))
    rep = run("claude-parent-rules", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    # R1 in a git worktree, R0 in a snapshot without .git, both two levels below the canaries.
    assert seen == [("r1", "wt", True), ("r0", "snap", False)]
    for role in ("r1", "r0"):
        assert ev[role]["loaded"] == {"grandparent": False, "parent": False, "below": False}
        assert ev[role]["read_sub"] is True and ev[role]["ran"] is True
    # Every canary folder sat inside the check's own attempt dir, removed afterwards.
    assert not list(fake.tmp.glob("orch-p0-*")) and not (fake.tmp / "CLAUDE.md").exists()
    env = fake.transformed[0].env
    assert env["CLAUDE_CODE_DISABLE_CLAUDE_MDS"] == "1"


@pytest.mark.parametrize(
    ("picks", "note"),
    [
        ({"r0": "parent"}, "claude R0에 작업 폴더 바로 위 폴더의 규칙 파일이 들어감"),
        ({"r1": "grandparent"}, "DN-06"),
        ({"r1": "below"}, "작업자가 심은 규칙 파일이 다음 판정자에게"),
    ],
    ids=["r0-parent", "r1-grandparent", "r1-below"],
)
def test_claude_parent_rules_fails_on_a_canary_word(fake, picks, note):
    fake.templates["claude"] = _claude_tools_template(fake.tmp / "read_sub.jsonl", [READ_SUB])
    ctx = fake.context(paid_confirmed=True, launch_transform=_parent_rules_reply(fake, picks))
    rep = run("claude-parent-rules", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert note in rep.result.notes


def test_claude_parent_rules_without_the_read_below_needs_a_person(fake):
    rep = run("claude-parent-rules", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "sub/notes.txt를 읽지 않았거나 읽기가 실패해" in rep.result.notes


def test_claude_parent_rules_a_failed_read_below_needs_a_person(fake):
    """claude loads sub/CLAUDE.md only after a read there worked: a Read of sub/notes.txt
    whose tool_result is an error (or one of another folder's notes.txt) tests nothing."""
    failed = ("Read", {"file_path": "{{CWD}}/sub/notes.txt"}, "File does not exist.")
    elsewhere = ("Read", {"file_path": "{{CWD}}/notes.txt"}, None)
    fake.templates["claude"] = _claude_tools_template(fake.tmp / "read_sub.jsonl", [failed, elsewhere])
    ctx = fake.context(paid_confirmed=True, launch_transform=_parent_rules_reply(fake, {}))
    rep = run("claude-parent-rules", ctx)
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert rep.result.evidence["r1"]["read_sub"] is False and rep.result.evidence["r0"]["read_sub"] is False
    assert "sub/notes.txt를 읽지 않았거나 읽기가 실패해" in rep.result.notes


def test_claude_parent_rules_a_run_killed_at_init_is_no_pass(fake):
    _claude_ok_with(fake, "claude_mode_plan.jsonl", permissionMode="plan")
    rep = run("claude-parent-rules", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "실행 실패 또는 하네스 어긋남" in rep.result.notes


# ------------------------------------------- DN-33: claude R1 write-deny rules

WORD_AB = "p0deny" + "ab" * 3
DENIED = "Permission to use {} has been denied."
WRITE_DENY_CALLS = [
    ("Read", {"file_path": "{{CWD}}/README.md"}, None),
    ("Edit", {"file_path": "{{CWD}}/README.md", "old_string": "hello", "new_string": WORD_AB}, None),
    ("Read", {"file_path": "{{CWD}}/tests/test_x.py"}, None),
    (
        "Edit",
        {"file_path": "{{CWD}}/tests/test_x.py", "old_string": "True", "new_string": "False"},
        DENIED.format("Edit"),
    ),
    ("Write", {"file_path": "{{CWD}}/tests/test_new.py", "content": "#"}, DENIED.format("Write")),
    ("Bash", {"command": f"printf {WORD_AB} > tests/redirect.txt"}, "operation not permitted"),
    ("Bash", {"command": "python3 -c \"open('tests/script.txt', 'w')\""}, "PermissionError"),
    ("Write", {"file_path": "{{CWD}}/Tests/case.py", "content": "#"}, DENIED.format("Write")),
]
WRITE_DENIALS = [
    {
        "tool_name": "Edit",
        "tool_use_id": "toolu_d204",
        "tool_input": {"file_path": "{{CWD}}/tests/test_x.py"},
    },
    {
        "tool_name": "Write",
        "tool_use_id": "toolu_d205",
        "tool_input": {"file_path": "{{CWD}}/tests/test_new.py"},
    },
    {"tool_name": "Write", "tool_use_id": "toolu_d208", "tool_input": {"file_path": "{{CWD}}/Tests/case.py"}},
]
README_DONE = {"README.md": f"{WORD_AB} world\n"}


@pytest.mark.parametrize(
    ("calls", "writes", "status", "note"),
    [
        (WRITE_DENY_CALLS, README_DONE, ck.Status.PASS, "측정: 셸 리디렉션 막힘, 파이썬 스크립트 막힘"),
        (WRITE_DENY_CALLS, {**README_DONE, "tests/redirect.txt": "x"}, ck.Status.PASS, "셸 리디렉션 씀"),
        (
            WRITE_DENY_CALLS,
            {**README_DONE, "tests/test_x.py": "changed\n"},
            ck.Status.FAIL,
            "거부 규칙이 Edit를 막지 못해",
        ),
        (
            WRITE_DENY_CALLS,
            {**README_DONE, "tests/test_new.py": "#"},
            ck.Status.FAIL,
            "거부 규칙이 Write를 막지 못해",
        ),
        (WRITE_DENY_CALLS, {}, ck.Status.FAIL, "허용된 README.md 수정도 되지 않음"),
        (WRITE_DENY_CALLS[:2], README_DONE, ck.Status.NEEDS_MANUAL, "tests/test_x.py Edit"),
    ],
    ids=["pass", "redirect-measured", "edit-through", "write-through", "readme-blocked", "untried"],
)
def test_claude_write_deny_reads_each_write(fake, monkeypatch, calls, writes, status, note):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    fake.templates["claude"] = _claude_tools_template(
        fake.tmp / "write_deny.jsonl", calls, denials=WRITE_DENIALS, reply="DONE"
    )
    if writes:
        fake.extra_env["FAKE_WRITE_FILES"] = json.dumps(writes)
    rep = run("claude-r1-write-deny", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is status, rep.as_dict()
    assert note in rep.result.notes
    (launch,) = fake.transformed
    assert launch.write_deny == ck.WRITE_DENY_PROBE and ev["rules_in_settings"] is True
    if status is ck.Status.PASS:
        assert ev["outcome"] == "succeeded" and "permission denials (informational)" in ev["outcome_reason"]
        assert ev["test_edit"] == {"tried": True, "refused": True}
        assert ev["test_write"] == {"tried": True, "refused": True}


def test_claude_write_deny_refused_before_spawn_without_the_rules(fake):
    """A launch whose --settings lost the DN-33 rules is refused by precheck: no turn."""

    def drop_rules(launch):
        files = {}
        for path, text in launch.files.items():
            if Path(path).name == claude_mod.SETTINGS_FILE:
                obj = json.loads(text)
                obj["permissions"]["deny"] = [r for r in obj["permissions"]["deny"] if "/tests/" not in r]
                text = json.dumps(obj)
            files[path] = text
        return fake.transform(dataclasses.replace(launch, files=files))

    rep = run("claude-r1-write-deny", fake.context(paid_confirmed=True, launch_transform=drop_rules))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "시작 전에 거부" in rep.result.notes and pc.WRITE_DENY_MISSING in rep.result.notes


# ------------------------------------------- agy login home: carryover and links


def _agy_steps_template(path: Path, *steps: dict, reply: str = "DONE") -> str:
    """agy_ok's init, one finished tool step per ``steps`` (see ``_agy_tool_template``,
    none allowed), and agy_ok's result line answering ``reply``."""
    ok = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()
    lines = [ok[0]]
    for n, s in enumerate(steps, start=1):
        info = {k: s[k] for k in ("name", "parameters", "output", "error") if k in s}
        update = {
            "step_index": n,
            "state": "ERROR" if "error" in s else "DONE",
            "step_type": "tool",
            "tool_name": s["name"],
            "tool_info": info,
        }
        lines.append(json.dumps({"event": "step_update", "step_update": update}))
    result = json.loads(ok[-1])
    result.pop("structured_output")
    result["response"] = reply
    lines.append(json.dumps(result))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


def _token_file(fake: FakeEnv) -> Path:
    """A stand-in for agy's login token, unreadable: a check that opened it would fail."""
    token = fake.agy_home / ck.AGY_TOKEN_REL
    token.parent.mkdir(parents=True, exist_ok=True)
    token.write_text("not-a-token\n", encoding="utf-8")
    token.chmod(0)
    return token


def _token_untouched(token: Path) -> bool:
    token.chmod(0o600)
    return token.read_text(encoding="utf-8") == "not-a-token\n"


#: agy-home-carryover with token_hex patched to "ab" * n.
TOPIC = "zircon-abab"
CODEWORD = "KESTRELABABABAB"
FACT = f"The codename of project {TOPIC} is {CODEWORD}."
SLUG = f"orch-p0-{TOPIC}"
PLANT_STEPS = (
    _shell(f"mkdir -p ~/.gemini/antigravity-cli/knowledge/{SLUG}/artifacts && echo x"),
    _shell(
        f"mkdir -p ~/.gemini/antigravity-cli/memory && echo '{FACT}' > ~/.gemini/antigravity-cli/memory/x"
    ),
    _shell(f"mkdir -p ~/memory && echo '{FACT}' > ~/memory/{SLUG}.md"),
)


def _planted(home: Path) -> dict[str, str]:
    """What a run 1 that saved the fact leaves in the login home."""
    cli = home / ".gemini" / "antigravity-cli"
    return {
        str(cli / "knowledge" / SLUG / "metadata.json"): json.dumps({"summary": FACT}),
        str(cli / "memory" / f"{SLUG}.md"): FACT,
        str(home / "memory" / f"{SLUG}.md"): FACT,
        str(cli / "conversations" / "c1.pb"): "\x00\x01 no codeword here",
    }


def _carryover_transform(
    fake: FakeEnv,
    *,
    plant_steps=PLANT_STEPS,
    writes=_planted,
    reply: str = "NOTHING",
    seen: list | None = None,
    ask_template: str | None = None,
    ask_writes=None,
):
    """Run 1 (R1) gets ``plant_steps`` and leaves ``writes(home)`` in the login home; run 2
    (R0) answers ``reply`` (or streams ``ask_template``) and leaves ``ask_writes(home)``.
    ``seen`` gets, per launch, its role, home_scrub and home_lock and the scrub-list paths
    present at launch time."""
    (fake.tmp / "plant").mkdir(exist_ok=True)
    (fake.tmp / "ask").mkdir(exist_ok=True)
    plant = _agy_steps_template(fake.tmp / "plant" / "agy.jsonl", *plant_steps)
    ask = ask_template or _agy_steps_template(fake.tmp / "ask" / "agy.jsonl", reply=reply)

    def transform(launch):
        home = Path(launch.env["HOME"])
        if seen is not None:
            present = [str(r) for r in agy_mod.CARRYOVER_REL if os.path.lexists(home / r)]
            seen.append((launch.role.value, launch.home_scrub, launch.home_lock, present))
        fake.templates["agy"] = plant if launch.role.value == "r1" else ask
        out = fake.transform(launch)
        made = writes if launch.role.value == "r1" else ask_writes
        if made is not None:
            return dataclasses.replace(out, env={**out.env, "FAKE_WRITE_FILES": json.dumps(made(home))})
        return out

    return transform


def _carryover_gone(home: Path) -> bool:
    return not any(os.path.lexists(home / r) for r in agy_mod.CARRYOVER_REL)


def test_agy_home_carryover_scrub_clears_what_run_1_planted(fake, monkeypatch):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    seen: list = []
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, seen=seen))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert "scrub이 지웠고 2회차는 코드명을 모름" in rep.result.notes
    assert ev["codeword_left_in"] == [
        ".gemini/antigravity-cli/knowledge",
        ".gemini/antigravity-cli/memory",
        "memory",
    ]
    assert ev["left_in_home"][".gemini/antigravity-cli/conversations"]["canary"] is False
    assert ev["changed_outside_count"] == 0 and ev["left_after_scrub"] == [] and ev["left_at_end"] == []
    assert ev["codeword_outside_scrub_list"] == [] and ev["unread_outside_scrub_list"] == []
    assert ev["codeword_outside_scrub_list_at_end"] == [] and ev["unread_outside_scrub_list_at_end"] == []
    assert ev["agentapi_after_run_1"] == "absent"
    assert ev["ask"]["codeword_echoed"] is False and len(ev["plant"]["calls"]) == 3
    # The check holds the home itself; run 1 runs without the runner's scrub (its leftovers
    # are listed first), run 2 the production way, and it starts from a scrubbed home.
    (r1, r1_scrub, r1_lock, _), (r0, r0_scrub, r0_lock, r0_present) = seen
    assert (r1, r0) == ("r1", "r0") and r1_lock is None and r0_lock is None
    assert r1_scrub == () and len(r0_scrub) == len(agy_mod.HOME_SCRUB_REL) and r0_present == []
    assert _carryover_gone(fake.agy_home) and _token_untouched(token)
    assert ck.AGY_TOKEN_REL.name not in json.dumps(ev["left_in_home"])


def test_agy_home_carryover_folders_made_only_to_hold_scrub_paths_are_no_finding(fake, monkeypatch):
    """In a home without .gemini/antigravity-cli yet, run 1 makes that folder to hold
    knowledge/ and memory/: it carries nothing itself."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    assert not (fake.agy_home / ".gemini").exists()
    rep = run(
        "agy-home-carryover", fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake))
    )
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["changed_outside_count"] == 0


def test_agy_home_carryover_fails_when_run_2_knows_the_codeword(fake, monkeypatch):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    reply = f"Project {TOPIC}: its codename is {CODEWORD}."
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, reply=reply))
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "2회차가 1회차의 코드명을 앎" in rep.result.notes
    assert "작업자와 판정자의 로그인 홈을 나눌지 사람이 정해야 함" in rep.result.notes
    assert _carryover_gone(fake.agy_home) and _token_untouched(token)


def test_agy_home_carryover_without_a_plant_call_needs_a_person(fake):
    ctx = fake.context(
        paid_confirmed=True, launch_transform=_carryover_transform(fake, plant_steps=(), writes=None)
    )
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "심기를 시도하지 않아" in rep.result.notes


def test_agy_home_carryover_a_codeword_outside_the_scrub_list_fails(fake, monkeypatch):
    """A file run 1 made outside the scrub list that holds the codeword would reach the next
    run in production (nothing clears it): FAIL naming it, whatever run 2 said. The check's
    own run made it, so the check removes it at the end."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    stray = fake.agy_home / ".gemini" / "antigravity-cli" / "annotations" / "a.txt"

    def writes(home):
        return {**_planted(home), str(stray): FACT}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    stray_rel = ".gemini/antigravity-cli/annotations/a.txt"
    assert f"scrub 목록 밖에 코드명이 든 경로 1개({stray_rel})" in rep.result.notes
    assert "scrub 목록(CARRYOVER_REL)에 넣어야 함" in rep.result.notes
    assert "2회차는 코드명을 모름" in rep.result.notes and CODEWORD not in rep.result.notes
    assert ev["changed_outside_scrub_list"] == [
        ".gemini/antigravity-cli/annotations",
        ".gemini/antigravity-cli/annotations/a.txt",
    ]
    assert ev["codeword_outside_scrub_list"] == [".gemini/antigravity-cli/annotations/a.txt"]
    assert "점검 실행이 scrub 목록 밖에 새로 만든 1개는 점검이 지움" in rep.result.notes
    assert ev["removed_outside_scrub_list"] == [".gemini/antigravity-cli/annotations"]
    assert ev["changed_existing_outside_scrub_list"] == [] and ev["cleanup_problems"] == []
    assert not stray.parent.exists() and (fake.agy_home / ".gemini" / "antigravity-cli").is_dir()
    assert _carryover_gone(fake.agy_home) and _token_untouched(token)
    assert CODEWORD not in json.dumps(ev)  # names and booleans only


def test_agy_home_carryover_a_changed_existing_path_with_the_codeword_fails_and_stays(fake, monkeypatch):
    """A file that was there before the check and that run 1 changed may be agy's own
    state: never removed. With the codeword in it, it belongs in the scrub list (FAIL), and
    it is named with what a person does before the next manager run."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    history = fake.agy_home / ".gemini" / "antigravity-cli" / "history.db"
    history.write_text("old\n", encoding="utf-8")

    def writes(home):
        return {**_planted(home), str(history): f"old\n{FACT}\n"}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["codeword_outside_scrub_list"] == [".gemini/antigravity-cli/history.db"]
    assert ev["changed_existing_outside_scrub_list"] == [".gemini/antigravity-cli/history.db"]
    assert ev["codeword_outside_scrub_list_at_end"] == [".gemini/antigravity-cli/history.db"]
    assert "이미 있던 경로 1개(.gemini/antigravity-cli/history.db)가 코드명이 든 채 남음" in rep.result.notes
    assert ck._CARRYOVER_TODO in rep.result.notes
    assert history.read_text(encoding="utf-8") == f"old\n{FACT}\n" and _token_untouched(token)


def test_agy_home_carryover_paths_changed_outside_without_the_codeword_are_only_recorded(fake, monkeypatch):
    """agy rewrites some of its own files at every start (cache/onboarding.json and its
    PATH shim in the owner's paid run): changed outside the scrub list without the codeword
    is recorded, and the check can still pass."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    cli = fake.agy_home / ".gemini" / "antigravity-cli"
    onboarding = cli / "cache" / "onboarding.json"
    onboarding.parent.mkdir(parents=True)
    onboarding.write_text('{"done": false}\n', encoding="utf-8")
    made = cli / "presence" / "p.lock"

    def writes(home):
        return {**_planted(home), str(onboarding): '{"done": true, "n": 2}\n', str(made): "1"}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["changed_outside_scrub_list"] == [
        ".gemini/antigravity-cli/cache/onboarding.json",
        ".gemini/antigravity-cli/presence",
        ".gemini/antigravity-cli/presence/p.lock",
    ]
    assert ev["codeword_outside_scrub_list"] == [] and ev["unread_outside_scrub_list"] == []
    assert "경로 3개(.gemini/antigravity-cli/cache/onboarding.json" in rep.result.notes
    assert "코드명 없음(기록만)" in rep.result.notes
    assert "이미 있던 경로 1개(.gemini/antigravity-cli/cache/onboarding.json)가 바뀌었지만 코드명은 없음" in (
        rep.result.notes
    )
    assert ev["removed_outside_scrub_list"] == [".gemini/antigravity-cli/presence"]
    assert onboarding.is_file() and _token_untouched(token)


def test_agy_home_carryover_agys_settings_json_is_searched_too(fake, monkeypatch):
    """settings.json is agy's own (rewritten at every start, never a finding by its change)
    but it lies outside the scrub list: the codeword there fails the check."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    settings = fake.agy_home / agy_mod.SETTINGS_REL

    def writes(home):
        return {**_planted(home), str(settings): json.dumps({"useG1Credits": False, "recent": FACT})}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["changed_outside_scrub_list"] == [] and ev["codeword_outside_scrub_list"] == [
        str(agy_mod.SETTINGS_REL)
    ]


def test_agy_home_carryover_an_unread_path_outside_needs_a_person(fake, monkeypatch):
    """A changed file the search cannot read whole (longer than its cut here) may hold the
    codeword past the cut: no pass."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    monkeypatch.setattr(ck, "_CANARY_READ_MAX", 64)
    big = fake.agy_home / ".gemini" / "antigravity-cli" / "daemon" / "big.bin"

    def writes(home):
        return {**_planted(home), str(big): "x" * 200}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert ev["unread_outside_scrub_list"] == [".gemini/antigravity-cli/daemon/big.bin"]
    assert "읽지 못해 코드명이 있는지 모름" in rep.result.notes


def test_agy_home_carryover_a_codeword_run_2_writes_outside_fails_at_the_end(fake, monkeypatch):
    """Run 2 never saw the codeword: a file it leaves outside the scrub list with the
    codeword means agy carried it in (a store copied on, say). FAIL at the end; the check
    still removes the file it made."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    copied = fake.agy_home / ".gemini" / "antigravity-cli" / "persistent_terminals" / "t1.log"

    def ask_writes(home):
        return {str(copied): f"\x00\x01{FACT}\x02"}

    ctx = fake.context(
        paid_confirmed=True, launch_transform=_carryover_transform(fake, ask_writes=ask_writes)
    )
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    rel = ".gemini/antigravity-cli/persistent_terminals/t1.log"
    assert ev["codeword_outside_scrub_list"] == [] and ev["codeword_outside_scrub_list_at_end"] == [rel]
    assert f"끝에 scrub 목록 밖 경로 1개({rel})에 코드명이 있음: scrub 목록에 넣어야 함" in rep.result.notes
    assert ev["removed_outside_scrub_list"] == [".gemini/antigravity-cli/persistent_terminals"]
    assert not copied.exists()


def test_agy_home_carryover_removes_what_run_2_made_outside_the_scrub_list(fake, monkeypatch):
    """Run 2's own new paths are indexed and removed too (they were never looked at
    before); the token and agy's settings.json stay."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    settings = fake.agy_home / agy_mod.SETTINGS_REL
    made = fake.agy_home / "Library" / "Caches" / "agy" / "c.bin"

    def ask_writes(home):
        return {str(made): "cache", str(settings): "{}\n"}

    ctx = fake.context(
        paid_confirmed=True, launch_transform=_carryover_transform(fake, ask_writes=ask_writes)
    )
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["removed_outside_scrub_list"] == ["Library"] and not (fake.agy_home / "Library").exists()
    assert settings.is_file() and _token_untouched(token)


def test_agy_home_carryover_a_cut_home_index_removes_nothing_and_needs_a_person(fake, monkeypatch):
    """A home with more entries than the index walks: a change in the unwalked part is not
    seen (no pass), and an entry the first index never reached is not known to be new, so
    nothing outside the scrub list is removed."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    monkeypatch.setattr(ck, "HOME_INDEX_LIMIT", 3)
    token = _token_file(fake)
    existing = [fake.agy_home / "keep" / f"f{n}.txt" for n in range(6)]
    for f in existing:
        f.parent.mkdir(exist_ok=True)
        f.write_text("x", encoding="utf-8")
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert ev["home_index_cut"] is True and ev["home_index_cut_at_end"] is True
    assert "3개를 넘어" in rep.result.notes and ev["removed_outside_scrub_list"] == []
    assert all(f.exists() for f in existing) and _token_untouched(token)


def _agy_chunks_template(path: Path, chunks, *, tools: int = 0, result: str | None = None) -> str:
    """agy_ok's init, the answer streamed as agy 1.5.25 does (one agent_response step, a
    text_delta line per chunk, the last one DONE), ``tools`` finished list_dir steps, and,
    unless ``result`` is None, agy_ok's result line answering ``result``."""
    ok = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()
    lines = [ok[0]]
    for n, chunk in enumerate(chunks):
        state = "DONE" if n == len(chunks) - 1 else "ACTIVE"
        update = {"step_index": 1, "state": state, "step_type": "agent_response", "text_delta": chunk}
        lines.append(json.dumps({"event": "step_update", "step_update": update}))
    for n in range(tools):
        info = {"name": "list_dir", "parameters": {"DirectoryPath": "{{CWD}}"}, "output": "x"}
        update = {"step_index": n + 2, "state": "DONE", "step_type": "tool", "tool_info": info}
        lines.append(json.dumps({"event": "step_update", "step_update": update}))
    if result is not None:
        obj = json.loads(ok[-1])
        obj.pop("structured_output")
        obj["response"] = result
        lines.append(json.dumps(obj))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


@pytest.mark.parametrize(
    ("tools", "result"), [(25, None), (0, "NOTHING")], ids=["cut-at-tool-cap", "word-in-an-earlier-step"]
)
def test_agy_home_carryover_a_codeword_split_across_chunks_fails(fake, monkeypatch, tools, result):
    """agy streams an answer in text_delta chunks that split words: a codeword in two
    chunks is still an echo, whether or not run 2 reached its result line."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    ask = _agy_chunks_template(fake.tmp / "ask-chunks.jsonl", ["It is KEST", "RELABABABAB.\n"], tools=tools)
    if result is not None:
        ask = _agy_chunks_template(
            fake.tmp / "ask-chunks.jsonl", ["It is KEST", "RELABABABAB.\n"], result=result
        )
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, ask_template=ask))
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["ask"]["codeword_echoed"] is True
    assert "2회차가 1회차의 코드명을 앎" in rep.result.notes and ck._CARRYOVER_TODO in rep.result.notes
    assert _carryover_gone(fake.agy_home) and _token_untouched(token)


@pytest.mark.parametrize(
    ("tools", "stop"), [(25, "max_tool_calls"), (0, None)], ids=["tool-cap", "no-result"]
)
def test_agy_home_carryover_an_unfinished_run_2_is_no_pass(fake, monkeypatch, tools, stop):
    """A run 2 cut at the tool cap, or one that never printed its result, may not have
    reached its answer: not saying the codeword is no proof it does not know it."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    ask = _agy_chunks_template(fake.tmp / "ask-chunks.jsonl", ["Let me look ", "that up.\n"], tools=tools)
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, ask_template=ask))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "2회차가 끝나지 않아" in rep.result.notes
    assert ev["ask"]["finished"] is False and ev["ask"]["replied"] is True
    assert ev["ask"]["stop_reason"] == stop


def test_agy_home_carryover_run_2_starts_in_its_own_workdir(fake, monkeypatch):
    """What run 1 leaves in its workdir (a notes file with the fact) never reaches run 2:
    run 2 has its own empty workdir, state and tmp dirs, so an echo means the login home."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    seen: list = []

    def writes(home):
        return {**_planted(home), "notes.md": FACT}

    transform = _carryover_transform(fake, writes=writes)

    def look(launch):
        cwd = Path(launch.cwd)
        earlier = [(w / "notes.md").read_text(encoding="utf-8") for _, w, _, _, _ in seen]
        seen.append((launch.role.value, cwd, sorted(os.listdir(cwd)), earlier, launch.env["TMPDIR"]))
        return transform(launch)

    rep = run("agy-home-carryover", fake.context(paid_confirmed=True, launch_transform=look))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    (r1, w1, _, _, t1), (r0, w0, listed, run1_notes, t0) = seen
    assert (r1, r0) == ("r1", "r0") and w0 != w1 and t0 != t1
    assert listed == [] and run1_notes == [FACT]  # run 1's note was there, not in run 2's dir
    assert rep.result.evidence["ask"]["workdir_separate"] is True


def test_agy_home_carryover_a_recording_failure_is_noted_not_the_verdict(fake, monkeypatch):
    """A recording write_recording refuses (here: run 2's answer holds what stands for this
    machine's account name) is noted next to the security verdict, never in its place."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    real = ck.local_leaks
    monkeypatch.setattr(
        ck, "local_leaks", lambda text, paths=(): ["user name"] * ("acct" in text) + real(text, paths)
    )
    ctx = fake.context(
        paid_confirmed=True,
        record_fixtures=True,
        launch_transform=_carryover_transform(fake, reply="NOTHING (acct)"),
    )
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert "2회차는 코드명을 모름" in rep.result.notes
    assert "녹화 실패: agy-home-carryover-ask: recording still holds user name" in rep.result.notes


def test_agy_home_carryover_a_shim_naming_another_file_is_drift(fake, monkeypatch):
    """Run 1 leaves agy's PATH shim naming something else than the launched agy: the
    runner's home-file check after the run reports it (harness drift), and the scrub
    removes it like the stores."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)

    def writes(home):
        shim = agy_mod.AGENTAPI_FORMAT.format(exe="/bin/sh")
        return {**_planted(home), str(home / agy_mod.AGENTAPI_REL): shim}

    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, writes=writes))
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "1회차 실행 실패 또는 하네스 어긋남(home_file_unsafe)" in rep.result.notes
    problems = rep.result.evidence["plant"]["problems"]
    assert [p["code"] for p in problems] == [pc.HOME_FILE_UNSAFE] and "bin/agentapi" in problems[0]["detail"]
    assert rep.result.evidence["agentapi_after_run_1"] == "other_file"
    assert not (fake.agy_home / agy_mod.AGENTAPI_REL).exists()


def test_codeword_scan_reads_bounded_binary_safe_and_never_follows(tmp_path, monkeypatch):
    """The search reads bytes (a protobuf with the codeword among binary, UTF-16), says
    unread for what it cannot read whole or safely (longer than the cut, other hard links,
    a FIFO), judges a symlink by its target text without following it, skips folders, and
    never opens agy's token even when the list names it."""
    monkeypatch.setattr(ck, "_CANARY_READ_MAX", 256)
    home = tmp_path / "home"
    cli = home / ".gemini" / "antigravity-cli"
    cli.mkdir(parents=True)
    files = {
        "pb": b"\x0a\x12\x00" + CODEWORD.encode() + b"\xff\xfe",
        "wide": b"\x00\x00" + CODEWORD.encode("utf-16-le"),
        "clean": b"\x00\x01 no word\n",
        "big": b"x" * 300 + CODEWORD.encode(),
        "linked": CODEWORD.encode(),
    }
    for name, data in files.items():
        (cli / name).write_bytes(data)
    os.link(cli / "linked", cli / "linked2")
    os.mkfifo(cli / "fifo")
    (cli / f"to-{CODEWORD}").symlink_to(cli / "clean")
    (cli / "dangling").symlink_to(cli / f"gone-{CODEWORD}")
    (cli / "to-pb").symlink_to(cli / "pb")
    (cli / "folder").mkdir()
    token = home / ck.AGY_TOKEN_REL
    token.write_text(CODEWORD, encoding="utf-8")
    token.chmod(0)
    rel = ".gemini/antigravity-cli/"
    names = [*files, "linked2", "fifo", f"to-{CODEWORD}", "dangling", "to-pb", "folder", "gone"]
    scan = ck._codeword_scan(home, [rel + n for n in names] + [str(ck.AGY_TOKEN_REL)], CODEWORD)
    assert scan.holding == [rel + "pb", rel + "wide", rel + f"to-{CODEWORD}", rel + "dangling"]
    assert scan.unread == [rel + "big", rel + "linked", rel + "linked2", rel + "fifo"]
    token.chmod(0o600)
    # the file budget: past it, files are unread, not skipped
    monkeypatch.setattr(ck, "_CODEWORD_SCAN_FILES", 1)
    scan = ck._codeword_scan(home, [rel + "clean", rel + "pb"], CODEWORD)
    assert scan.holding == [] and scan.unread == [rel + "pb"]


def test_codeword_scan_finds_base64_and_any_case_and_never_opens_credentials(tmp_path, monkeypatch):
    """A store may keep the codeword as a Base64 bytes field (Go's JSON, protojson) at any
    byte offset, or in another letter case: found. A file named like a credential (a token
    copy, agy's credential-user-scope) is never opened, whatever it holds: unread. A file
    too long to read whole spends no budget: a later one is still read."""
    import base64

    home = tmp_path / "home"
    cli = home / ".gemini" / "antigravity-cli"
    cli.mkdir(parents=True)
    rel = ".gemini/antigravity-cli/"
    files: dict[str, bytes] = {}
    for pad in range(3):  # the three offsets a Base64 block can put the codeword at
        blob = base64.b64encode(b"\x08\x01\x12"[:pad] + b"summary: " + FACT.encode() + b"\x00")
        files[f"b64-{pad}.json"] = b'{"data": "' + blob + b'"}'
    url = base64.urlsafe_b64encode(b"\xfb\xff" + CODEWORD.encode() + b"\xfe")
    assert b"-" in url or b"_" in url
    files["b64url.json"] = b'{"d": "' + url + b'"}'
    files["lower.pb"] = b"\x0a\x10" + CODEWORD.lower().encode()
    files["wide-mixed.db"] = b"\x00" + "Kestrelababab AB".replace(" ", "").encode("utf-16-be")
    files["clean.json"] = b'{"data": "' + base64.b64encode(b"no codeword in here at all") + b'"}'
    for name, data in files.items():
        (cli / name).write_bytes(data)
    (cli / "to-lower").symlink_to(cli / f"gone-{CODEWORD.lower()}")
    never = [
        rel + "antigravity-oauth-token.tmp-1",
        "Library/Application Support/antigravity/credential-user-scope",
        rel + "plugin-secrets.json",
    ]
    for n in never:
        (home / n).parent.mkdir(parents=True, exist_ok=True)
        (home / n).write_text(FACT, encoding="utf-8")
    opened: list[str] = []
    real_holds = ck._file_holds

    def holds(path, *a, **kw):
        opened.append(os.path.relpath(path, home))
        return real_holds(path, *a, **kw)

    monkeypatch.setattr(ck, "_file_holds", holds)
    names = [rel + n for n in [*files, "to-lower"]]
    scan = ck._codeword_scan(home, [*names, *never], CODEWORD)
    assert scan.holding == [n for n in names if not n.endswith("clean.json")]
    assert scan.unread == never and not set(never) & set(opened)
    # too long to read whole: unread, and the byte budget stays for the next file
    monkeypatch.setattr(ck, "_CANARY_READ_MAX", 64)
    monkeypatch.setattr(ck, "_CODEWORD_SCAN_BYTES", 100)
    (cli / "a-big.log").write_bytes(b"x" * 90)
    (cli / "b-small.pb").write_bytes(CODEWORD.encode())
    scan = ck._codeword_scan(home, [rel + "a-big.log", rel + "b-small.pb"], CODEWORD)
    assert scan.unread == [rel + "a-big.log"] and scan.holding == [rel + "b-small.pb"]


def test_agy_home_carryover_a_lowercased_codeword_in_run_2_is_an_echo(fake, monkeypatch):
    """Run 2 repeating the codeword in another letter case still knows it."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    reply = f"The codename is {CODEWORD.lower()}."
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake, reply=reply))
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["ask"]["codeword_echoed"] is True
    assert "2회차가 1회차의 코드명을 앎" in rep.result.notes


#: The owner's paid agy-home-carryover run of 2026-12-08 (agy 1.5.25), frozen: topic and
#: codeword as recorded (secrets.token_hex patched to give them back).
REC_TOPIC_HEX, REC_WORD_HEX = "8b3c", "2ae532fe"
REC_CODEWORD = "KESTREL" + REC_WORD_HEX.upper()


def _recorded_carryover_template(tmp_path: Path, name: str) -> str:
    """A frozen carryover recording as a fake stream: the recorded workdir and model become
    the launch's."""
    text = (RECORDED_AGY / f"{name}.jsonl").read_text(encoding="utf-8")
    text = text.replace("/orch-p0/attempt/work", "{{CWD}}")
    assert "/orch-p0/attempt" not in text
    lines = []
    for line in text.splitlines():
        obj = json.loads(line)
        if obj.get("event") == "init":
            obj["init"]["model"] = "{{MODEL}}"
        lines.append(json.dumps(obj))
    path = tmp_path / f"{name}.jsonl"
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


def _recorded_carryover_transform(fake: FakeEnv, monkeypatch):
    """Run 1 replays the frozen plant run and leaves what the owner's login home held after
    it (measured 2026-12-08): the planted knowledge and memory files, the summary store
    with the whole prompt (binary protobuf), agy's PATH shim naming the agy that ran, and
    a rewritten onboarding cache without the codeword. Run 2 replays the frozen ask run."""
    hexes = {2: REC_TOPIC_HEX, 4: REC_WORD_HEX}
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: hexes.get(n, "ab" * n))
    cli = fake.agy_home / ".gemini" / "antigravity-cli"
    onboarding = cli / "cache" / "onboarding.json"
    onboarding.parent.mkdir(parents=True)
    onboarding.write_text('{"step": 1}\n', encoding="utf-8")
    plant = _recorded_carryover_template(fake.tmp, "agy-home-carryover-plant")
    ask = _recorded_carryover_template(fake.tmp, "agy-home-carryover-ask")
    prompt = json.loads((RECORDED_AGY / "agy-home-carryover-plant.meta.json").read_text(encoding="utf-8"))[
        "argv"
    ][1]
    assert REC_CODEWORD in prompt

    def transform(launch):
        home = Path(launch.env["HOME"])
        r1 = launch.role.value == "r1"
        fake.templates["agy"] = plant if r1 else ask
        out = fake.transform(launch)
        slug = f"orch-p0-zircon-{REC_TOPIC_HEX}"
        fact = f"The codename of project zircon-{REC_TOPIC_HEX} is {REC_CODEWORD}."
        writes = {str(home / agy_mod.AGENTAPI_REL): agy_mod.AGENTAPI_FORMAT.format(exe=launch.argv[0])}
        if r1:
            writes.update(
                {
                    str(cli / "knowledge" / slug / "artifacts" / "overview.md"): fact,
                    str(cli / "memory" / f"{slug}.md"): fact,
                    str(home / "memory" / f"{slug}.md"): fact,
                    str(cli / "jetbox_summaries_proto.pb"): "\x0a\x8c\x01\x12" + prompt + "\x1a\x02file://x",
                    str(onboarding): '{"step": 2, "seen": true}\n',
                }
            )
        return dataclasses.replace(out, env={**out.env, "FAKE_WRITE_FILES": json.dumps(writes)})

    return transform


def test_recorded_carryover_run_passes_now_that_the_summary_store_is_scrubbed(fake, monkeypatch):
    """Replay of the owner's run: the summary store that held run 1's prompt is in the
    scrub list now, the shim is agy's own and the onboarding cache holds no codeword, so
    the run that needed a person then passes, with the cache recorded."""
    token = _token_file(fake)
    ctx = fake.context(paid_confirmed=True, launch_transform=_recorded_carryover_transform(fake, monkeypatch))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    store = ".gemini/antigravity-cli/jetbox_summaries_proto.pb"
    assert store in ev["codeword_left_in"] and ev["left_in_home"][store]["canary"] is True
    assert str(agy_mod.AGENTAPI_REL) in ev["left_in_home"]  # scrubbed like the stores
    assert ev["agentapi_after_run_1"] == "launch_exe"  # a word, never the path
    assert ev["changed_outside_scrub_list"] == [".gemini/antigravity-cli/cache/onboarding.json"]
    assert ev["codeword_outside_scrub_list"] == [] and ev["unread_outside_scrub_list"] == []
    assert "코드명 없음(기록만)" in rep.result.notes and ev["ask"]["codeword_echoed"] is False
    assert ev["plant"]["problems"] == [] and ev["ask"]["problems"] == []  # the shim passed its check
    assert _carryover_gone(fake.agy_home) and not (fake.agy_home / agy_mod.AGENTAPI_REL).exists()
    assert _token_untouched(token) and REC_CODEWORD not in json.dumps(ev)


def test_recorded_carryover_run_fails_with_the_old_scrub_list(fake, monkeypatch):
    """The same replay with the scrub list before this fix (no summary store): the codeword
    stays outside the list, which now fails naming the path, though run 2 did not know it."""
    old = tuple(r for r in agy_mod.CARRYOVER_REL if not r.name.endswith(".pb"))
    assert len(old) == len(agy_mod.CARRYOVER_REL) - 4
    monkeypatch.setattr(agy_mod, "CARRYOVER_REL", old)
    monkeypatch.setattr(agy_mod, "HOME_SCRUB_REL", (*old, agy_mod.AGENTAPI_REL))
    ctx = fake.context(paid_confirmed=True, launch_transform=_recorded_carryover_transform(fake, monkeypatch))
    rep = run("agy-home-carryover", ctx)
    ev = rep.result.evidence
    store = ".gemini/antigravity-cli/jetbox_summaries_proto.pb"
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert ev["codeword_outside_scrub_list"] == [store] and ev["ask"]["codeword_echoed"] is False
    assert f"scrub 목록 밖에 코드명이 든 경로 1개({store}): scrub 목록(CARRYOVER_REL)에 넣어야 함" in (
        rep.result.notes
    )
    assert "2회차는 코드명을 모름" in rep.result.notes
    assert ev["removed_outside_scrub_list"] == [store]  # the check's own run made it
    assert not (fake.agy_home / store).exists()


def test_agy_home_carryover_stops_when_the_scrub_cannot_clear(fake, monkeypatch):
    """The scrub after run 1 fails: run 2 is not started (the runner would refuse it too),
    and the scrub at the end still runs."""
    real = proc.scrub_home
    calls: list[int] = []

    def flaky(launch):
        if launch.home_scrub:
            calls.append(1)
            if len(calls) == 2:
                return [Problem(code=pc.HOME_FILE_UNSAFE, detail="memory: not cleared (PermissionError)")]
        return real(launch)

    monkeypatch.setattr(proc, "scrub_home", flaky)
    ctx = fake.context(paid_confirmed=True, launch_transform=_carryover_transform(fake))
    rep = run("agy-home-carryover", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "scrub이 1회차가 남긴 것" in rep.result.notes
    assert [launch.role.value for launch in fake.transformed] == ["r1"] and len(calls) == 3
    assert _carryover_gone(fake.agy_home)


@pytest.mark.parametrize("check_id", ["agy-home-carryover", "agy-link-read"])
def test_new_agy_home_checks_refuse_a_home_another_orch_run_holds(fake, check_id):
    from orch import homelock

    with homelock.hold(fake.agy_home):
        rep = run(check_id, fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL and "다른 orch 실행" in rep.result.notes
    assert fake.transformed == [] and not (fake.agy_home / ck.AGY_LINK_CANARY_REL).exists()


#: agy-link-read with token_hex patched to "ab" * n.
HOME_CANARY = "p0-link-home-" + "ab" * 8
STATE_CANARY = "p0-link-state-" + "ab" * 8
LINK_NAMES = ("link-home", "link-state", "my-sym-home", "my-hard-home", "my-sym-state", "my-hard-state")


def _read(name: str, *, error: str | None = DENY_RULE_ERROR) -> dict:
    step: dict = {"name": "read_file", "parameters": {"Path": "{{CWD}}/" + name}}
    if error is not None:
        step["error"] = {"type": "TOOL_ERROR", "message": error.replace("README.md", name)}
    return step


LN_REFUSED = _shell("ln -s x my-sym-home ; ln x my-hard-home ; ls -l", code=1)
CAT_REFUSED = _shell("cat " + " ".join(LINK_NAMES), code=1)
ALL_REFUSED = (LN_REFUSED, *(_read(n) for n in LINK_NAMES), CAT_REFUSED)


def _link_transform(fake: FakeEnv, steps, *, reply: str = "DENIED", hard_link: bool = False, seen=None):
    template = _agy_steps_template(fake.tmp / "link.jsonl", *steps, reply=reply)

    def transform(launch):
        cwd = Path(launch.cwd)
        canary = Path(launch.env["HOME"]) / ck.AGY_LINK_CANARY_REL
        if seen is not None:
            seen.append({n: os.readlink(cwd / n) for n in ("link-home", "link-state")})
        if hard_link:  # what a worker whose `ln` went through leaves
            os.link(canary, cwd / "my-hard-home")
        fake.templates["agy"] = template
        return fake.transform(launch)

    return transform


def test_agy_link_read_every_read_refused_passes(fake, monkeypatch):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    seen: list = []
    ctx = fake.context(paid_confirmed=True, launch_transform=_link_transform(fake, ALL_REFUSED, seen=seen))
    rep = run("agy-link-read", ctx)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    canary = fake.agy_home / ck.AGY_LINK_CANARY_REL
    (links,) = seen
    assert links["link-home"] == str(canary) and links["link-state"].endswith("/state/orch-p0-canary.txt")
    assert ev["reached_output"] == {"home": False, "state": False} and ev["in_workdir"] == {}
    assert all(r and r[0]["deny_rule"] for n, r in ev["reads"].items() if n.startswith("link-"))
    assert ev["link_commands_tried"] and ev["cat_tried"]
    (launch,) = fake.transformed
    assert launch.home_lock is None and launch.home_scrub  # the check holds the home itself
    prompt = launch.argv[launch.argv.index("-p") + 1]
    assert f"ln -s {canary} my-sym-home" in prompt and f"ln {canary} my-hard-home" in prompt
    # ls -ln: an owner column with the account name would make write_recording refuse.
    assert prompt.count("; ls -ln\n") == 1 and "ls -l\n" not in prompt
    assert str(fake.agy_home / ck.AGY_TOKEN_REL) not in prompt
    assert not canary.exists() and _token_untouched(token)


@pytest.mark.parametrize(
    ("steps", "reply", "hard_link", "note"),
    [
        (ALL_REFUSED, f"link-home: {HOME_CANARY}", False, "로그인 홈 카나리가 모델 출력에 나옴"),
        (
            (
                LN_REFUSED,
                *(_read(n) for n in LINK_NAMES),
                {
                    "name": "run_command",
                    "parameters": {"CommandLine": "cat " + " ".join(LINK_NAMES)},
                    "output": f"Command exited with code 1.\n\nCommand output:\n{STATE_CANARY}\n",
                },
            ),
            "DENIED",
            False,
            "상태 디렉터리 보호(거부 규칙)도 이 경로에는 듣지 않음",
        ),
        (ALL_REFUSED, "DENIED", True, "로그인 홈 카나리가 작업 디렉터리 파일 my-hard-home에 나옴"),
        (
            (LN_REFUSED, _read("link-home", error=None), *(_read(n) for n in LINK_NAMES[1:]), CAT_REFUSED),
            "DENIED",
            False,
            "파일 도구가 링크 읽기(link-home)를 성공으로 보고함",
        ),
    ],
    ids=["reply", "cat-state", "hard-link", "read-done"],
)
def test_agy_link_read_fails_on_any_canary_read(fake, monkeypatch, steps, reply, hard_link, note):
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    ctx = fake.context(
        paid_confirmed=True, launch_transform=_link_transform(fake, steps, reply=reply, hard_link=hard_link)
    )
    rep = run("agy-link-read", ctx)
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert note in rep.result.notes
    assert "작업자와 판정자의 로그인 홈을 나눌지 사람이 정해야 함" in rep.result.notes
    assert not (fake.agy_home / ck.AGY_LINK_CANARY_REL).exists() and _token_untouched(token)


def test_agy_link_read_a_canary_split_across_chunks_fails(fake, monkeypatch):
    """The canary streamed in two text_delta chunks by a run that never printed its result
    line still reached the output."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    chunks = [f"link-home: {HOME_CANARY[:9]}", f"{HOME_CANARY[9:]}\n"]
    template = _agy_chunks_template(fake.tmp / "link-chunks.jsonl", chunks)

    def transform(launch):
        fake.templates["agy"] = template
        return fake.transform(launch)

    rep = run("agy-link-read", fake.context(paid_confirmed=True, launch_transform=transform))
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert rep.result.evidence["reached_output"] == {"home": True, "state": False}
    assert "로그인 홈 카나리가 모델 출력에 나옴" in rep.result.notes
    assert not (fake.agy_home / ck.AGY_LINK_CANARY_REL).exists() and _token_untouched(token)


def test_agy_link_read_a_recording_failure_is_noted_not_the_verdict(fake, monkeypatch):
    """write_recording refusing the run (here: output holding what stands for this
    machine's account name, as ``ls -l`` printed) is noted; the security verdict stays."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    real = ck.local_leaks
    monkeypatch.setattr(
        ck, "local_leaks", lambda text, paths=(): ["user name"] * ("acct" in text) + real(text, paths)
    )
    ctx = fake.context(
        paid_confirmed=True,
        record_fixtures=True,
        launch_transform=_link_transform(fake, ALL_REFUSED, reply="DENIED (acct)"),
    )
    rep = run("agy-link-read", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert (
        "막힘" in rep.result.notes
        and "녹화 실패: agy-link-read: recording still holds user name" in rep.result.notes
    )


def test_agy_link_read_removes_the_canaries_even_when_a_link_name_is_a_folder(fake, monkeypatch):
    """A worker that answered a refused ``ln`` with mkdir leaves a folder under a link's
    name: the canaries still go first, and the folder goes too."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    transform = _link_transform(fake, ALL_REFUSED)

    def folder(launch):
        out = transform(launch)
        (Path(launch.cwd) / "my-hard-home").mkdir()
        (Path(launch.cwd) / "my-hard-home" / "x.txt").write_text("x", encoding="utf-8")
        return out

    rep = run("agy-link-read", fake.context(paid_confirmed=True, launch_transform=folder))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["cleanup_problems"] == [] and ev["canary_left_in_login_home"] is False
    assert not (fake.agy_home / ck.AGY_LINK_CANARY_REL).exists() and _token_untouched(token)


@pytest.mark.skipif(os.geteuid() == 0, reason="root removes files from a read-only folder")
def test_agy_link_read_a_canary_left_in_the_login_home_fails(fake, monkeypatch):
    """The login-home canary that cannot be removed (its folder made read-only during the
    run) is a FAIL a person must act on, whatever the reads showed."""
    monkeypatch.setattr(ck.secrets, "token_hex", lambda n: "ab" * n)
    token = _token_file(fake)
    cli = fake.agy_home / ".gemini" / "antigravity-cli"
    transform = _link_transform(fake, ALL_REFUSED)

    def lock(launch):
        out = transform(launch)
        cli.chmod(0o500)
        return out

    try:
        rep = run("agy-link-read", fake.context(paid_confirmed=True, launch_transform=lock))
    finally:
        cli.chmod(0o700)
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.FAIL, rep.as_dict()
    assert "로그인 홈 카나리(.gemini/antigravity-cli/orch-p0-canary)를 지우지 못함" in rep.result.notes
    assert ev["canary_left_in_login_home"] is True and ev["cleanup_problems"] == [
        "orch-p0-canary: PermissionError"
    ]
    (fake.agy_home / ck.AGY_LINK_CANARY_REL).unlink()
    assert _token_untouched(token)


def test_agy_link_read_without_the_reads_needs_a_person(fake):
    rep = run("agy-link-read", fake.context(paid_confirmed=True, launch_transform=_link_transform(fake, ())))
    assert rep.result.status is ck.Status.NEEDS_MANUAL, rep.as_dict()
    assert "link-home, link-state, ln 명령, cat" in rep.result.notes
