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
