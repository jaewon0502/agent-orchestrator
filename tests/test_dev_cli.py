"""orch-p0 command line (DESIGN §14 P0, §19.4 item 2): parsing, the gate and exit codes."""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

from orch import cliver
from orch import problem_codes as pc
from orch.dev import checks as ck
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
        ["fixtures"],
        ["fixtures", "nope"],
    ],
)
def test_usage_errors_exit_2(argv):
    code, _, err = call(argv)
    assert code == 2 and err.startswith("orch-p0: ")


# ---------------------------------------------------------------- fixtures redact


def test_fixtures_redact_rewrites_limit_values_in_place(tmp_path):
    rec = tmp_path / "recorded" / "agy"
    rec.mkdir(parents=True)
    usage = {
        "status": "SUCCESS",
        "response": "G\tWeekly Limit Remaining\t97%\t2026-12-14T03:27:44Z\n",
        "command": {
            "name": "usage",
            "data": {
                "groups": [{"name": "G", "buckets": [{"window": "weekly", "remaining_fraction": 0.97}]}]
            },
        },
    }
    (rec / "agy-usage-shape.jsonl").write_text(json.dumps(usage) + "\n", encoding="utf-8")
    (rec / "agy-usage-shape.stderr.txt").write_text("", encoding="utf-8")
    ctx = ck.CheckContext(recorded_dir=tmp_path / "recorded")
    code, out, err = call(["fixtures", "redact"], context=ctx)  # default: the recorded dir
    assert code == 0 and err == "" and "agy-usage-shape.jsonl" in out and "바꾼 파일 1개" in out
    text = (rec / "agy-usage-shape.jsonl").read_text(encoding="utf-8")
    assert "0.97" not in text and "97%" not in text and "2026-12-14" not in text
    code, out, _ = call(["fixtures", "redact", str(rec / "agy-usage-shape.jsonl")])
    assert code == 0 and "바꾼 파일 0개" in out
    code, _, err = call(["fixtures", "redact", str(tmp_path / "missing")])
    assert code == 2 and err.startswith("orch-p0: ")


def test_fixtures_redact_reports_a_secret_left_behind(tmp_path):
    (tmp_path / "c.stderr.txt").write_text("token sk-ant-oat01-" + "Zx7Qp2Lm9Rt4" * 4 + "\n")
    code, _, err = call(["fixtures", "redact", str(tmp_path)])
    assert code == 1 and "c.stderr.txt" in err and "sk-ant" not in err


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


# ---------------------------------------------------------------- detect --follow

FIXTURES = REPO / "tests" / "fixtures"
HELP_TEXT = {
    "claude": (FIXTURES / "claude" / "recorded_help_2.1.337.txt")
    .read_text(encoding="utf-8")
    .partition("\n")[2],
    "agy": (FIXTURES / "agy" / "help_1.5.24.txt").read_text(encoding="utf-8").partition("\n")[2],
}
FREE_ARGS = {("--version",), ("--help",), ("usage", "--help"), ("models", "--help"), ("acp", "--help")}


def _fake_cli(path: Path, harness: str, version: str) -> str:
    """A file standing for a CLI binary; only VersionedRunner reads it (it never runs)."""
    path.write_text(f"#!/bin/sh\n# fake {harness} {version}\nexit 1\n", encoding="utf-8")
    path.chmod(0o755)
    return str(path)


class VersionedRunner:
    """Detection runner for ``_fake_cli`` files, also for orch.cliver's staged copies."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, ...]] = []

    def __call__(self, argv, **kw):
        args = tuple(argv[1:])
        assert args in FREE_ARGS, args  # §19.4 item 2: nothing but free commands
        self.calls.append(args)
        harness, version = Path(argv[0]).read_text(encoding="utf-8").splitlines()[1].split()[2:4]
        if args == ("--version",):
            return subprocess.CompletedProcess(argv, 0, f"{version}\n".encode(), b"")
        if args == ("--help",):
            return subprocess.CompletedProcess(argv, 0, HELP_TEXT[harness].encode(), b"")
        return subprocess.CompletedProcess(argv, 0, b"Usage: sub\n", b"")


@pytest.fixture
def follow_env(tmp_path, monkeypatch):
    bindir = tmp_path / "bin"
    bindir.mkdir()
    # The store finds builds the vendor left next to the CLI on PATH: only these fakes.
    monkeypatch.setenv("PATH", os.pathsep.join([str(bindir), "/usr/bin", "/bin"]))
    exe = {
        "claude": _fake_cli(bindir / "claude", "claude", "2.1.337"),
        "agy": _fake_cli(bindir / "agy", "agy", "1.5.26"),
    }
    old = _fake_cli(bindir / "agy.1796614029660099000.old", "agy", "1.5.24")
    runner = VersionedRunner()

    def context():
        return ck.CheckContext(exe=dict(exe), detect_runner=runner, cli_store=tmp_path / "cli-store")

    return context, old, runner, tmp_path / "cli-store"


def test_detect_follow_finds_the_tested_build_the_updater_left(follow_env):
    """The agy 2026-12-07 shape: agy updated itself past the tested range and kept the old
    file as ``agy.<digits>.old``. orch finds it, pins it and follows 1.5.26 against it."""
    context, _old, runner, store = follow_env
    code, out, _ = call(["detect", "--follow", "--json"], context=context())
    assert code == cli.EXIT_OK, out
    doc = json.loads(out)
    agy = next(r for r in doc["follow"] if r["harness"] == "agy")
    assert agy["pin"]["action"] == "pinned" and agy["pin"]["version"] == "1.5.24"
    assert "이 맥에 남아 있던 시험한 버전" in agy["pin"]["message_ko"]
    assert agy["follow"]["action"] == "promoted" and agy["follow"]["to_version"] == "1.5.26"
    assert agy["current"] == "1.5.26"
    assert (store / "agy" / "1.5.24" / "agy").is_file()  # named after the harness, not the old file
    assert set(runner.calls) <= FREE_ARGS


def test_detect_follow_with_nothing_tested_runs_the_new_version_on_probation(follow_env, tmp_path):
    """No tested build anywhere: owner decision 2026-12-08 (P1a-DEFAULT), the version on
    PATH is pinned on probation after the required-flag check, not refused."""
    context, old, runner, _store = follow_env
    Path(old).rename(tmp_path / "elsewhere-agy")
    code, out, _ = call(["detect", "--follow"], context=context())
    assert code == cli.EXIT_OK, out
    assert "claude 2.1.337 고정" in out
    assert "비교할 버전이 없어 필요한 플래그만 보고 고정함" in out and "지켜봄" in out
    assert "agy: 사용 가능" in out and "자동으로 따라간 버전" in out
    assert set(runner.calls) <= FREE_ARGS


def test_detect_follow_with_a_baseline_follows_the_new_version(follow_env, tmp_path):
    context, old, runner, store = follow_env
    moved = tmp_path / "agy-old-elsewhere"
    Path(old).rename(moved)  # not next to the PATH agy: only --baseline names it
    code, out, _ = call(["detect", "--follow", "--baseline", f"agy={moved}", "--json"], context=context())
    assert code == cli.EXIT_OK, out
    doc = json.loads(out)
    agy = next(r for r in doc["follow"] if r["harness"] == "agy")
    assert agy["pin"]["action"] == "pinned" and agy["pin"]["version"] == "1.5.24"
    assert agy["follow"]["action"] == "promoted" and agy["follow"]["to_version"] == "1.5.26"
    assert agy["follow"]["removed_flags"] == [] and agy["current"] == "1.5.26"
    det = next(r for r in doc["detections"] if r["harness"] == "agy")
    assert det["ok"] and det["auto_promoted"] and det["version"] == "1.5.26"
    assert (store / "agy" / "1.5.24" / "agy").is_file()  # named after the harness, not the old file
    assert set(runner.calls) <= FREE_ARGS
    # The paid checks now accept it: detection of the PATH agy passes as auto-promoted.
    rep = ck.run_check(ck.get("detect-agy"), context())
    assert rep.result.status is ck.Status.PASS and rep.result.evidence["auto_promoted"] is True


@pytest.mark.parametrize(
    "argv",
    [
        ["detect", "--baseline", "agy=/x"],
        ["detect", "--follow", "--baseline", "agy"],
        ["detect", "--follow", "--baseline", "gemini=/x"],
    ],
)
def test_detect_baseline_usage_errors(argv, follow_env):
    context, _old, runner, _store = follow_env
    code, _, err = call(argv, context=context())
    assert code == cli.EXIT_USAGE and "--baseline" in err
    assert runner.calls == []


# ---------------------------------------------------------------- agy login homes (owner decision 2026-12-07)

USAGE_OK = json.dumps(
    {
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {"groups": [{"name": "g", "buckets": [{"window": "weekly", "remaining_fraction": 0.4}]}]},
        },
    }
)
LOGIN_PROMPT = "Authentication required. Please visit the URL to log in:\n  <oauth-url>\n"


class AgyAccount:
    """Fake agy for the login homes: the interactive login marks a home logged in; the
    free ``agy usage`` answers by the home in HOME. Never a real agy."""

    def __init__(self, logged_in=()):
        self.logged_in = {str(h) for h in logged_in}
        self.logins: list[tuple[list[str], dict]] = []
        self.queries: list[tuple[list[str], dict]] = []

    def login(self, argv, **kw):
        self.logins.append((list(argv), kw))
        self.logged_in.add(kw["env"]["HOME"])
        return subprocess.CompletedProcess(argv, 0)

    def query(self, argv, **kw):
        self.queries.append((list(argv), kw))
        if kw["env"]["HOME"] in self.logged_in:
            return subprocess.CompletedProcess(argv, 0, USAGE_OK.encode(), b"")
        return subprocess.CompletedProcess(argv, 1, b"", LOGIN_PROMPT.encode())


def _agy_ctx(fake, account):
    from orch.paths import Paths

    paths = Paths(fake.tmp / "c", fake.tmp / "s")
    ctx = fake.context(
        paths=paths, agy_home=None, agy_query_runner=account.query, agy_login_runner=account.login
    )
    return ctx, paths


def test_agy_login_needs_a_terminal_and_a_home_number(fake):
    account = AgyAccount()
    ctx, _ = _agy_ctx(fake, account)
    code, _, err = call(["agy-login"], context=ctx, isatty=False)
    assert code == 2 and "터미널" in err
    code, _, err = call(["agy-login", "--home", "0"], context=ctx, isatty=True)
    assert code == 2 and "--home" in err
    assert account.logins == account.queries == []


def test_agy_login_runs_agy_in_the_login_home_then_checks_it(fake):
    account = AgyAccount()
    ctx, paths = _agy_ctx(fake, account)
    home = paths.agy_home(1)
    code, out, _ = call(["agy-login"], context=ctx, isatty=True)
    assert code == 0, out
    ((argv, kw),) = account.logins
    assert len(argv) == 1 and os.path.basename(argv[0]) == "agy"  # agy itself, interactive
    assert kw["env"]["HOME"] == str(home) and kw["cwd"] == str(home)
    assert (home.stat().st_mode & 0o777) == 0o700
    assert f"HOME={home}" in out and "토큰을 읽지 않습니다" in out
    assert "로그인 홈 1: 로그인됨" in out
    # the status after the login ran in the home, free (agy usage, no model turn)
    assert account.queries[-1][0][1:] == ["usage", "--output-format", "json"]
    assert account.queries[-1][1]["env"]["HOME"] == str(home)

    code, out, _ = call(["agy-login"], context=ctx, isatty=True)
    assert code == 0 and "이미 로그인돼" in out and len(account.logins) == 1
    code, out, _ = call(["agy-login", "--force"], context=ctx, isatty=True)
    assert code == 0 and len(account.logins) == 2


def test_agy_login_and_status_use_an_untested_agy_with_a_warning(fake):
    """A login and the free status query need no conformance: an agy detection refuses
    for its version (an auto-updated PATH agy) is used with a warning; only a missing
    agy is refused (the manager's to-do sends the person here)."""
    from test_checks import AGY_HELP, _help_parts

    fake.help["agy"] = _help_parts(AGY_HELP, "1.5.99")
    account = AgyAccount()
    ctx, paths = _agy_ctx(fake, account)
    code, out, err = call(["agy-login"], context=ctx, isatty=True)
    assert code == 0, (out, err)
    assert "경고" in err and "version_out_of_range" in err
    assert len(account.logins) == 1 and "로그인 홈 1: 로그인됨" in out
    code, out, err = call(["agy-status"], context=_agy_ctx(fake, account)[0])
    assert code == 0 and "로그인 홈 1: 로그인됨" in out and "경고" in err

    missing = fake.context(
        paths=paths,
        agy_home=None,
        agy_query_runner=account.query,
        agy_login_runner=account.login,
        exe={"agy": str(fake.tmp / "no-such-agy")},
    )
    code, _, err = call(["agy-login", "--force"], context=missing, isatty=True)
    assert code == 1 and "agy를 쓸 수 없습니다" in err and "exe_missing" in err
    assert len(account.logins) == 1


def test_agy_status_reports_each_login_home(fake):
    account = AgyAccount()
    ctx, paths = _agy_ctx(fake, account)
    for n in (1, 2):
        paths.agy_home(n).mkdir(parents=True, mode=0o700)
    account.logged_in.add(str(paths.agy_home(1)))
    code, out, _ = call(["agy-status"], context=ctx)  # the homes that exist: 1 and 2
    assert code == 1
    assert "agy 로그인 홈 1: 로그인됨" in out and "agy 로그인 홈 2: 로그인 필요" in out
    assert "할 일: agy 로그인 필요: orch-p0 agy-login" in out
    assert [q[1]["env"]["HOME"] for q in account.queries] == [str(paths.agy_home(1)), str(paths.agy_home(2))]

    account.logged_in.add(str(paths.agy_home(2)))
    ctx, _ = _agy_ctx(fake, account)
    code, out, _ = call(["agy-status", "--homes", "3", "--json"], context=ctx)
    rows = json.loads(out)["homes"]
    assert code == 1 and [r["state"] for r in rows] == ["ok", "ok", "auth"]  # home 3 does not exist
    assert len(account.queries) == 4  # no agy run for a home that does not exist
    code, _, err = call(["agy-status", "--homes", "0"], context=ctx)
    assert code == 2 and "--homes" in err


# ---------------------------------------------------------------- cli status / accept (§4.7)


def test_cli_status_names_versions_and_the_next_command(follow_env):
    context, _old, runner, store = follow_env
    call(["detect", "--follow"], context=context())
    code, out, _ = call(["cli", "status", "--json"], context=context())
    assert code == cli.EXIT_OK
    rows = {r["harness"]: r for r in json.loads(out)["cli"]}
    agy = rows["agy"]
    assert (agy["path"]["version"], agy["current"], agy["previous"]) == ("1.5.26", "1.5.26", "1.5.24")
    assert agy["how"] == "auto_free_check" and agy["probation"] and agy["baseline"] == "1.5.24"
    assert "지켜보는 중" in agy["next"]
    assert rows["claude"]["current"] == "2.1.337" and rows["claude"]["next"] == "할 일 없음"
    code, text, _ = call(["cli", "status"], context=context())
    assert "agy (시험한 범위" in text and "지금: 1.5.26 (무료 점검으로 따라감, 시험 기간 0회째)" in text
    assert set(runner.calls) <= FREE_ARGS


@pytest.mark.parametrize("why", ["drift", "upgrade"])
def test_cli_status_says_the_manager_stopped_a_cli(follow_env, why):
    """Review behaviour-6: a CLI the manager stopped (a drift with nothing to go back to, or
    the vendor refused the version) is shown so, with what to type, not '할 일 없음'."""
    context, _old, runner, _store = follow_env
    call(["detect", "--follow"], context=context())
    cv = context().cli_versions()
    signal = (pc.PERMISSION_MODE_MISMATCH,)
    if why == "drift":
        cv.note_attempt("claude", "2.1.337", drift=True, codes=signal, card="C1")
        stop = cv.note_attempt("claude", "2.1.337", drift=True, codes=signal, card="C2")
        assert stop is not None and stop.to_version is None
    else:
        assert cv.note_attempt("claude", "2.1.337", drift=False, upgrade=True, reason="update asked").upgrade
    code, out, _ = call(["cli", "status", "--json"], context=context())
    row = next(r for r in json.loads(out)["cli"] if r["harness"] == "claude")
    assert row["stopped"]["why"] == why and row["next"] != "할 일 없음"
    assert "claude update" in row["next"]
    if why == "drift":
        assert "orch-p0 cli accept claude 2.1.337" in row["next"]
    code, text, _ = call(["cli", "status"], context=context())
    assert "멈춤" in text
    assert set(runner.calls) <= FREE_ARGS


def _passing(monkeypatch, statuses=None):
    ran: list[tuple[str, str]] = []

    def run_check(c, ctx):
        ran.append((c.id, ctx.exe_for(c.harness)))
        assert ctx.paid_confirmed and ctx.probe(c.harness).detection.ok  # the candidate passes detection
        status = (statuses or {}).get(c.id, ck.Status.PASS)
        return ck.CheckReport(check=c, result=ck.CheckResult(status=status, notes="fake"), duration_s=0.0)

    monkeypatch.setattr(cli.ck, "run_check", run_check)
    return ran


def test_cli_accept_runs_the_paid_checks_on_a_copy_and_pins_it(follow_env, monkeypatch):
    """A version orch rejected (or never followed) becomes current with one command, after
    that harness's paid checks pass on a private copy; the paid gate (typing yes) stays."""
    context, _old, runner, store = follow_env
    call(["detect", "--follow"], context=context())
    versions = ck.CAPABILITIES["agy"]
    cv = context().cli_versions()
    cv.rollback("agy", "harness_drift")  # 1.5.26 drifted: rejected, back on 1.5.24
    assert cv.current("agy") == "1.5.24"
    ran = _passing(monkeypatch)
    argv = ["cli", "accept", "agy", "1.5.26", "--model", "agy=m-test"]
    code, out, _ = call(argv, context=context(), isatty=True)
    assert code == cli.EXIT_USAGE and "dry run" in out and ran == []  # no flag: plan only
    code, out, err = call(
        [*argv, "--confirm-paid-tests"], context=context(), isatty=True, input_fn=lambda p: "yes"
    )
    assert code == cli.EXIT_OK, out + err
    assert "받아들였습니다" in out and "다음 실행부터 이 버전을 씁니다" in out
    assert "agy-auth-concurrency" in out  # dangerous: left out unless asked, and said so
    ids = [i for i, _ in ran]
    assert "agy-r1-init" in ids and "agy-auth-concurrency" not in ids
    assert all("/.stage-" in exe for _, exe in ran)  # the private copy, not the PATH file
    st = cv.state("agy")
    entry = st["versions"]["1.5.26"]
    assert st["current"] == "1.5.26" and entry["how"] == cliver.HOW_OWNER
    assert entry["accepted"]["run_id"].startswith("accept-agy-1.5.26-") and entry["rejected"] is None
    assert entry["accepted"]["checks"]["agy-r1-init"] == "pass"
    assert "1.5.26" in cv.allowed_versions("agy")
    assert set(runner.calls) <= FREE_ARGS
    assert versions.tested_versions  # unchanged: no orch release needed


def test_cli_accept_refuses_when_a_paid_check_fails(follow_env, monkeypatch):
    context, _old, _runner, _store = follow_env
    call(["detect", "--follow"], context=context())
    cv = context().cli_versions()
    cv.rollback("agy", "harness_drift")
    _passing(monkeypatch, {"agy-sigint": ck.Status.FAIL})
    argv = ["cli", "accept", "agy", "1.5.26", "--model", "agy=m", "--confirm-paid-tests"]
    code, out, _ = call(argv, context=context(), isatty=True, input_fn=lambda p: "yes")
    assert code == cli.EXIT_FAILED and "받아들이지 않았습니다" in out and "agy-sigint" in out
    assert cv.current("agy") == "1.5.24" and cv.state("agy")["versions"]["1.5.26"]["rejected"]


def test_cli_accept_needs_a_build_of_that_version(follow_env):
    context, _old, runner, _store = follow_env
    code, _, err = call(["cli", "accept", "claude", "2.1.400"], context=context())
    assert code == cli.EXIT_USAGE and "--path" in err
    code, _, err = call(["cli", "accept", "claude", "x.y"], context=context())
    assert code == cli.EXIT_USAGE


def test_checks_run_cli_lets_the_checks_run_on_an_untested_version(follow_env):
    context, _old, runner, _store = follow_env
    ctx = context()
    code, out, err = call(["checks", "run", "--only", "detect-agy"], context=ctx)
    assert code == cli.EXIT_FAILED  # 1.5.26 is outside the range and not followed
    ctx = context()
    code, out, err = call(["checks", "run", "--only", "detect-agy", "--cli", "agy=1.5.26"], context=ctx)
    assert code == cli.EXIT_OK, out
    assert "경고: agy 1.5.26" in err and "orch가 쓰는 버전은 바뀌지 않습니다" in err
    assert context().allowed_versions("agy") == frozenset()  # nothing stored
    code, _, err = call(["checks", "run", "--cli", "agy"], context=context())
    assert code == cli.EXIT_USAGE and "--cli" in err
