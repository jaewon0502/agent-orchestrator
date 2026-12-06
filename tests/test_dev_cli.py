"""orch-p0 command line (DESIGN §14 P0, §19.4 item 2): parsing, the gate and exit codes."""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

from orch.dev import cli
from test_checks import FakeEnv

REPO = Path(__file__).resolve().parents[1]


def never_asked(prompt):
    raise AssertionError("the gate must not ask")


def call(argv, *, context=None, isatty=False, input_fn=never_asked):
    out, err = io.StringIO(), io.StringIO()
    code = cli.main(argv, context=context, isatty=isatty, input_fn=input_fn, out=out, err=err)
    return code, out.getvalue(), err.getvalue()


@pytest.fixture
def fake(tmp_path, monkeypatch) -> FakeEnv:
    return FakeEnv(tmp_path, monkeypatch)


def nothing_ran(fake: FakeEnv) -> bool:
    return fake.reader_calls == [] and fake.transformed == [] and fake.detect_calls == []


# ---------------------------------------------------------------- list


def test_list_json():
    code, out, _ = call(["checks", "list", "--json"])
    assert code == 0
    rows = json.loads(out)["checks"]
    kinds = {r["kind"] for r in rows}
    assert kinds == {"free", "paid", "manual"}
    paid = next(r for r in rows if r["id"] == "agy-auth-concurrency")
    assert paid["dangerous"] is True and paid["expected_calls"] == 3


def test_list_human_by_kind():
    code, out, _ = call(["checks", "list", "--kind", "manual"])
    assert code == 0 and "[수동]" in out and "manual-tui-shell-slash" in out and "[유료]" not in out


# ---------------------------------------------------------------- run: free


def test_run_selected_free_checks_json(tmp_path):
    code, out, err = call(["checks", "run", "--only", "redaction-selftest", "fixtures-classify", "--json"])
    assert code == 0, err
    doc = json.loads(out)
    assert [r["id"] for r in doc["results"]] == ["redaction-selftest", "fixtures-classify"]
    assert doc["counts"]["pass"] == 2 and doc["exit_code"] == 0


def test_default_run_is_free_only(fake):
    code, out, err = call(["checks", "run"], context=fake.context())
    assert code == 0, out
    assert "(무료)" in out and "(유료)" not in out and "(수동)" not in out
    assert fake.reader_calls == [] and fake.transformed == []
    assert "합계 11개" in out


def test_failed_check_exits_1(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    code, out, _ = call(["checks", "run", "--only", "detect-claude"], context=env.context())
    assert code == 1 and "실패" in out and "version_out_of_range" in out


# ---------------------------------------------------------------- run: the paid gate


def test_paid_without_flag_is_a_dry_run(fake):
    code, out, _ = call(
        ["checks", "run", "--only", "claude-r1-init-auth"], context=fake.context(), isatty=True
    )
    assert code == 2 and "dry run" in out and "모델 턴 1회" in out
    assert nothing_ran(fake)


def test_paid_kind_without_flag_is_a_dry_run(fake):
    code, out, _ = call(["checks", "run", "--kind", "paid"], context=fake.context(), isatty=True)
    assert code == 2 and "전체 모델 턴" in out and "agy-auth-concurrency" not in out
    assert nothing_ran(fake)


def test_paid_flag_without_terminal_refuses(fake):
    argv = ["checks", "run", "--only", "claude-r1-init-auth", "--confirm-paid-tests"]
    code, out, _ = call(argv, context=fake.context(), isatty=False)
    assert code == 2 and "터미널" in out
    assert nothing_ran(fake)


def test_paid_flag_wrong_word_refuses(fake):
    argv = ["checks", "run", "--only", "claude-r1-init-auth", "--confirm-paid-tests"]
    code, _, _ = call(argv, context=fake.context(), isatty=True, input_fn=lambda p: "y")
    assert code == 2 and nothing_ran(fake)


def test_paid_flag_terminal_and_yes_runs(fake):
    asked = []
    argv = [
        "checks",
        "run",
        "--only",
        "claude-r1-init-auth",
        "agy-usage-shape",
        "--confirm-paid-tests",
        "--json",
    ]
    code, out, err = call(
        argv, context=fake.context(), isatty=True, input_fn=lambda p: asked.append(p) or "yes"
    )
    assert code == 0, out
    assert len(asked) == 1 and "전체 모델 턴 1회" in err  # plan goes to stderr in --json mode
    doc = json.loads(out)
    assert [r["status"] for r in doc["results"]] == ["pass", "pass"]
    assert fake.reader_calls == [("claude_oauth_token", "claude-setup-token")]


def test_paid_record_fixtures_flag(fake):
    ctx = fake.context()
    argv = ["checks", "run", "--only", "agy-usage-shape", "--confirm-paid-tests", "--record-fixtures"]
    code, out, _ = call(argv, context=ctx, isatty=True, input_fn=lambda p: "yes")
    assert code == 0, out
    assert (ctx.recorded_root() / "agy" / "agy-usage-shape.jsonl").exists() and "녹화:" in out


def test_dangerous_needs_its_own_flag(fake):
    code, _, err = call(
        ["checks", "run", "--only", "agy-auth-concurrency", "--confirm-paid-tests"],
        context=fake.context(),
        isatty=True,
    )
    assert code == 2 and "--include-dangerous" in err and nothing_ran(fake)
    code, out, _ = call(
        ["checks", "run", "--only", "agy-auth-concurrency", "--include-dangerous"],
        context=fake.context(),
        isatty=True,
    )
    assert code == 2 and "위험" in out and nothing_ran(fake)


def test_exe_override(fake):
    code, out, _ = call(["detect", "--claude", "/nonexistent/claude", "--json"], context=fake.context())
    assert code == 1
    rows = {r["harness"]: r for r in json.loads(out)["detections"]}
    assert rows["claude"]["problems"][0]["code"] == "exe_missing" and rows["agy"]["ok"] is True


# ---------------------------------------------------------------- usage errors


@pytest.mark.parametrize(
    "argv",
    [
        [],
        ["nope"],
        ["checks"],
        ["checks", "run", "--only", "no-such-check"],
        ["checks", "run", "--kind", "cheap"],
        ["checks", "run", "--bogus"],
    ],
)
def test_usage_errors_exit_2(argv):
    code, _, err = call(argv)
    assert code == 2 and err.startswith("orch-p0: ")


# ---------------------------------------------------------------- detect


def test_detect_json(fake):
    code, out, _ = call(["detect", "--json"], context=fake.context())
    assert code == 0
    rows = json.loads(out)["detections"]
    assert [(r["harness"], r["version"], r["ok"]) for r in rows] == [
        ("claude", "2.1.336", True),
        ("agy", "1.5.24", True),
    ]


def test_detect_human_refusal(tmp_path, monkeypatch):
    env = FakeEnv(tmp_path, monkeypatch, claude_version="2.1.338")
    code, out, _ = call(["detect"], context=env.context())
    assert code == 1 and "claude: 거부" in out and "agy: 사용 가능" in out


# ---------------------------------------------------------------- delegation


def test_measure_delegates_to_the_recorder(tmp_path, capsys):
    rec = tmp_path / "r.jsonl"
    rec.write_text(json.dumps({"rec": "sample", "ts": 1.0, "mem_available": 1 << 30}) + "\n")
    assert cli.main(["measure", "summarize", str(rec)]) == 0
    assert "샘플 1개" in capsys.readouterr().out


def test_mcp_stub_delegates(monkeypatch):
    seen = []
    from orch.mcp import server

    monkeypatch.setattr(server, "main", lambda argv: seen.append(list(argv)) or 0)
    assert cli.main(["mcp-stub", "--record", "/x"]) == 0
    assert seen == [["--record", "/x"]]


def test_python_dash_m_entry():
    env = {**os.environ, "PYTHONPATH": str(REPO / "src")}
    cp = subprocess.run(
        [sys.executable, "-m", "orch.dev", "checks", "list", "--kind", "free"],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
        stdin=subprocess.DEVNULL,
    )
    assert cp.returncode == 0, cp.stderr
    assert "fixtures-classify" in cp.stdout


def test_real_entry_refuses_paid_run_from_a_pipe(tmp_path):
    # No isatty injection: the production TTY detection must see the pipe and refuse.
    # HOME is empty and PATH holds no claude/agy, so even a broken gate could not reach a model.
    home, empty_bin = tmp_path / "home", tmp_path / "bin"
    home.mkdir()
    empty_bin.mkdir()
    env = {
        "HOME": str(home),
        "PATH": f"{empty_bin}:/usr/bin:/bin",
        "PYTHONPATH": str(REPO / "src"),
        **{n: "yes" for n in ("ORCH_CONFIRM_PAID_TESTS", "CONFIRM_PAID_TESTS", "ORCH_P0_YES", "CI", "YES")},
    }
    argv = ["checks", "run", "--only", "claude-r1-init-auth", "--confirm-paid-tests"]
    argv += ["--model", "claude=m-test"]  # DR-16: a paid run names its model
    cp = subprocess.run(
        [sys.executable, "-m", "orch.dev", *argv],
        env=env,
        input="yes\n",
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert cp.returncode == cli.EXIT_USAGE, cp.stdout + cp.stderr
    assert "터미널이 아니어서 거부합니다" in cp.stdout + cp.stderr
