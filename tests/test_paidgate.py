"""Paid-test gate and keychain reader (DESIGN §19.1, §19.4 item 2)."""

import io
import subprocess
from dataclasses import dataclass

import pytest

from orch.dev import keychain, paidgate


@dataclass
class FakeCheck:
    id: str
    route: str
    expected_calls: int
    dangerous: bool = False


PLAN = [
    FakeCheck("claude-a", "claude_plan via setup-token", 2),
    FakeCheck("claude-b", "claude_plan via setup-token", 3),
    FakeCheck("agy-a", "google_plan via OS login", 4, dangerous=True),
]


def never_called(prompt):
    raise AssertionError("input must not be read")


def gate(*, flag, tty, answer=None, checks=PLAN):
    out = io.StringIO()
    asked = []

    def input_fn(prompt):
        asked.append(prompt)
        if isinstance(answer, BaseException):
            raise answer
        return answer

    ok = paidgate.confirm_paid(checks, flag_given=flag, isatty=tty, input_fn=input_fn, out=out)
    return ok, out.getvalue(), asked


def test_plan_lists_checks_and_route_totals():
    lines = paidgate.plan_lines(PLAN)
    text = "\n".join(lines)
    assert "claude-a: 경로 claude_plan via setup-token, 모델 턴 2회" in text
    assert "claude_plan via setup-token: 점검 2개, 모델 턴 5회" in text
    assert "google_plan via OS login: 점검 1개, 모델 턴 4회" in text
    assert "전체 모델 턴 9회" in text
    assert "agy-a" in text and "위험" in text


def test_without_flag_prints_plan_and_refuses():
    ok, out, asked = gate(flag=False, tty=True, answer="yes")
    assert ok is False and asked == []
    assert "dry run" in out and "전체 모델 턴 9회" in out


def test_flag_without_terminal_refuses():
    ok, out, asked = gate(flag=True, tty=False, answer="yes")
    assert ok is False and asked == []
    assert "터미널" in out and "전체 모델 턴 9회" in out


def test_flag_terminal_and_yes_confirms():
    ok, out, asked = gate(flag=True, tty=True, answer="yes")
    assert ok is True and len(asked) == 1
    assert "전체 모델 턴 9회" in out


@pytest.mark.parametrize("answer", ["", "y", "YES", "Yes", "yes please", "no"])
def test_anything_but_yes_refuses(answer):
    ok, out, _ = gate(flag=True, tty=True, answer=answer)
    assert ok is False and "거부" in out


@pytest.mark.parametrize("exc", [EOFError(), KeyboardInterrupt()])
def test_no_input_refuses(exc):
    ok, out, _ = gate(flag=True, tty=True, answer=exc)
    assert ok is False and "거부" in out


def test_surrounding_whitespace_is_ignored():
    assert gate(flag=True, tty=True, answer="  yes\n")[0] is True


def test_environment_never_confirms(monkeypatch):
    for name in ("ORCH_CONFIRM_PAID_TESTS", "CONFIRM_PAID_TESTS", "ORCH_P0_YES", "CI", "YES"):
        monkeypatch.setenv(name, "yes")
    ok, _, asked = gate(flag=False, tty=False, answer="yes")
    assert ok is False and asked == []
    ok, _, asked = gate(flag=True, tty=False, answer="yes")
    assert ok is False and asked == []


def test_no_paid_checks_needs_no_confirmation():
    ok, out, asked = gate(flag=False, tty=False, checks=[])
    assert ok is True and out == "" and asked == []


# ---------------------------------------------------------------- keychain


class FakeRun:
    def __init__(self, returncode=0, stdout=b"", stderr=b"", exc=None):
        self.result = subprocess.CompletedProcess([], returncode, stdout, stderr)
        self.exc = exc
        self.calls = []

    def __call__(self, argv, **kw):
        self.calls.append((argv, kw))
        if self.exc is not None:
            raise self.exc
        return self.result


SECRET = "sk-ant-oat01-" + "Q" * 40


def test_keychain_refuses_without_confirmation():
    run = FakeRun(stdout=SECRET.encode())
    for confirmed in (False, None, "yes", 1):
        with pytest.raises(PermissionError):
            keychain.read_generic_password("acct", confirmed_paid=confirmed, run=run)
    assert run.calls == []


def test_keychain_argv_and_value():
    run = FakeRun(stdout=(SECRET + "\n").encode())
    assert keychain.read_generic_password("claude-setup-token", confirmed_paid=True, run=run) == SECRET
    ((argv, kw),) = run.calls
    assert argv == [
        "/usr/bin/security",
        "find-generic-password",
        "-s",
        "agent-orchestrator",
        "-a",
        "claude-setup-token",
        "-w",
    ]
    assert kw["stdin"] is subprocess.DEVNULL and kw["capture_output"] is True
    assert kw["env"] == {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}


@pytest.mark.parametrize(
    ("run", "match"),
    [
        (FakeRun(returncode=44, stderr=b"could not be found"), "no keychain item"),
        (FakeRun(returncode=1, stdout=SECRET.encode(), stderr=SECRET.encode()), "exited 1"),
        (FakeRun(stdout=b"\n"), "empty keychain item"),
        (FakeRun(exc=subprocess.TimeoutExpired(["security"], 60)), "did not answer"),
        (FakeRun(exc=FileNotFoundError(2, "nope")), "could not run"),
    ],
)
def test_keychain_errors_never_hold_the_value(run, match):
    with pytest.raises(keychain.KeychainError, match=match) as exc:
        keychain.read_generic_password("acct", confirmed_paid=True, run=run)
    assert SECRET not in str(exc.value)


def test_read_credential_hides_value():
    def reader(account, *, confirmed_paid):
        assert account == "acct" and confirmed_paid is True
        return SECRET

    cred = keychain.read_credential("claude_oauth_token", "acct", confirmed_paid=True, reader=reader)
    assert cred.kind == "claude_oauth_token" and cred.value == SECRET
    assert SECRET not in repr(cred)
