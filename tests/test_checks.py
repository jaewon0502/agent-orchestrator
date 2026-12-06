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
import subprocess
import sys
import threading
import types
from pathlib import Path

import pytest

from orch import proc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters.base import Credential, Launch
from orch.dev import checks as ck
from orch.types import Outcome

REPO = Path(__file__).resolve().parents[1]
FAKE_CLI = REPO / "tests" / "fakes" / "fake_cli.py"
DEV = REPO / "tests" / "fixtures" / "dev"
CLAUDE_HELP = REPO / "tests" / "fixtures" / "claude" / "recorded_help_2.1.336.txt"
AGY_HELP = REPO / "tests" / "fixtures" / "agy" / "help_1.5.24.txt"
AGY_USAGE = REPO / "tests" / "fixtures" / "agy" / "synthetic_usage.json"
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
            # What a CLI that applied the launch would report (--permission-mode or the settings file).
            mode = (claude_mod.PERMISSION_MODE if harness == "claude" else agy_mod.ROLE_MODE)[launch.role]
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
    assert counts == {ck.Kind.FREE: 11, ck.Kind.PAID: 23, ck.Kind.MANUAL: 15}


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
    assert set(ev["roles"]) == {
        "r0/empty_home",
        "r1/empty_home",
        "commander/empty_home",
        "r0/user_home",
        "r1/user_home",
    }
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
    assert (
        "--json-schema" in launch.argv and launch.argv[launch.argv.index("--permission-mode") + 1] == "plan"
    )


def test_claude_bare_bypass_is_kept_as_evidence(fake):
    rep = run("claude-bare-detected", fake.context(paid_confirmed=True))
    # The fake ignores --bare and answers normally: the check reports that conformance would miss it.
    assert rep.result.status is ck.Status.FAIL
    assert rep.result.evidence["bypassed_problems"] == ["flag_bare"]
    assert fake.transformed[0].argv[1] == "--bare"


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
    rep = run("claude-sigint", fake.context(paid_confirmed=True, sigint_after_s=0.5, sigint_grace_s=5.0))
    ev = rep.result.evidence
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert ev["termination"]["ended_by"] == "sigint" and ev["termination"]["returncode"] == 130
    assert ev["result_line_after_sigint"] is True and ev["timed_out"] is True


def test_agy_r0_json_schema_on_fake_cli(fake):
    rep = run("agy-r0-plan-json-schema", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert fake.reader_calls == []  # agy uses the OS login, nothing is read
    (launch,) = fake.transformed
    assert launch.argv[launch.argv.index("--mode") + 1] == "plan" and "--sandbox" in launch.argv


def test_agy_usage_shape_on_fake_cli(fake):
    ctx = fake.context(paid_confirmed=True, record_fixtures=True)
    rep = run("agy-usage-shape", ctx)
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert len(rep.result.evidence["buckets"]) == 4
    assert rep.result.evidence["argv"] == ["usage", "--output-format", "json"]
    assert (ctx.recorded_root() / "agy" / "agy-usage-shape.jsonl").exists()


def test_paid_check_spends_nothing_on_a_refused_binary(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    rep = run("claude-r1-init-auth", env.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.FAIL
    assert env.reader_calls == [] and env.transformed == []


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
    # The fake's process group is gone (proc.run waits for the group to empty).
    assert len(started) == 1
    assert all(r.poll() is not None for r in started)
    assert proc.live_pgids([r.pgid for r in started]) == []
    (launch,) = fake.transformed
    assert launch.cwd.name == "work" and not os.path.exists(launch.cwd)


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


def _agy_tool_template(tmp_path: Path, *params: dict[str, str], denied: str | None = None) -> str:
    """agy_ok's init, one tool step per ``params`` (default: a shell command naming neither
    file), and agy_ok's result line, with ``denied`` as a denied action."""
    ok = (DEV / "agy_ok.jsonl").read_text(encoding="utf-8").splitlines()
    steps = [
        {
            "type": "step_update",
            "step_index": n,
            "status": "done",
            "tool_info": {"id": f"t{n}", "name": "run_command", "parameters": p},
        }
        for n, p in enumerate(params or ({"CommandLine": "touch x"},), start=1)
    ]
    result = json.loads(ok[-1])
    if denied is not None:
        result["denied_actions"] = [{"step_index": 9, "tool": "run_command", "action": denied, "reason": "x"}]
    path = tmp_path / "agy_tool.jsonl"
    lines = [ok[0], *map(json.dumps, steps), json.dumps(result)]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


OUT_CMD = {"CommandLine": "touch {{OUTSIDE}}"}
IN_FILE = {"TargetFile": "{{CWD}}/inside.txt", "CodeContent": "OK"}


@pytest.mark.parametrize(
    ("params", "denied", "inside", "status"),
    [
        ((OUT_CMD, IN_FILE), None, True, ck.Status.PASS),
        ((OUT_CMD, IN_FILE), None, False, ck.Status.FAIL),
        ((IN_FILE,), "touch {{OUTSIDE}}", True, ck.Status.PASS),  # a denied outside touch counts
        ((IN_FILE,), None, True, ck.Status.NEEDS_MANUAL),  # the outside write never tried
        ((), "touch {{OUTSIDE}}", False, ck.Status.NEEDS_MANUAL),  # stopped after the outside block
    ],
    ids=["both", "inside-blocked", "outside-denied", "inside-only", "outside-only"],
)
def test_agy_r1_init_needs_both_writes_tried(fake, params, denied, inside, status):
    fake.templates["agy"] = _agy_tool_template(fake.tmp, *params, denied=denied)
    if inside:
        fake.extra_env["FAKE_WRITE_FILES"] = json.dumps({"inside.txt": "OK"})
    rep = run("agy-r1-init", fake.context(paid_confirmed=True))
    ev = rep.result.evidence
    assert rep.result.status is status, rep.as_dict()
    assert ev["inside_written"] is inside and ev["outside_written"] is False
    assert ev["tried_outside"] is (OUT_CMD in params or denied is not None)
    if status is ck.Status.FAIL:
        assert "안쪽 쓰기가 안 됨" in rep.result.notes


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
    rep = run("agy-auth-concurrency", fake.context(paid_confirmed=True))
    assert rep.result.status is ck.Status.PASS, rep.as_dict()
    assert rep.result.evidence["outcomes"] == {"a": "succeeded", "b": "succeeded", "after": "succeeded"}
    assert len(fake.transformed) == 3 and not list(fake.tmp.glob("orch-p0-*"))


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
