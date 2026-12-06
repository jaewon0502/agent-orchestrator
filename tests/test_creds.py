"""orch.creds with a fake ``security`` runner (DESIGN §2.1, §6.3). The real keychain is never touched."""

from __future__ import annotations

import subprocess

import pytest

from orch import creds
from orch.adapters.claude import CREDENTIAL_ENV
from orch.creds import (
    CLAUDE_OAUTH_KIND,
    CLAUDE_TOKEN_ACCOUNT,
    SECURITY,
    SERVICE,
    CredentialError,
    KeychainSource,
    credential_for,
    keychain_add_argv,
)
from orch.model import Offering

VALUE = "test-keychain-value-0123456789"


class FakeRunner:
    def __init__(self, returncode: int = 0, stdout: bytes = b"", exc: BaseException | None = None):
        self.returncode, self.stdout, self.exc = returncode, stdout, exc
        self.calls: list[list[str]] = []

    def __call__(self, argv):
        self.calls.append(list(argv))
        if self.exc is not None:
            raise self.exc
        return subprocess.CompletedProcess(
            list(argv), self.returncode, self.stdout, b"security: secret detail"
        )


class DictSource:
    def __init__(self, values):
        self.values = values
        self.asked: list[str] = []

    def read(self, account):
        self.asked.append(account)
        return self.values.get(account)


def offering(harness: str, route: str) -> Offering:
    return Offering(
        id=Offering.make_id(harness, route, "default", None),
        harness=harness,
        route=route,
        model_alias="default",
        model="m",
        effort=None,
        model_vendor="anthropic" if harness == "claude" else "google",
        limit_owner="x",
    )


@pytest.fixture(autouse=True)
def no_real_security(monkeypatch):
    """Any path to the real ``security`` fails the test."""

    def refuse(*a, **kw):
        raise AssertionError("the real security command must not run in tests")

    monkeypatch.setattr(creds, "_run", refuse)


# --------------------------------------------------------------------------- keychain source


def test_read_argv_and_value():
    run = FakeRunner(stdout=(VALUE + "\n").encode())
    src = KeychainSource(runner=run)
    assert src.read(CLAUDE_TOKEN_ACCOUNT) == VALUE
    assert run.calls == [[SECURITY, "find-generic-password", "-s", SERVICE, "-a", CLAUDE_TOKEN_ACCOUNT, "-w"]]
    assert SECURITY == "/usr/bin/security"


def test_missing_item_is_none():
    assert KeychainSource(runner=FakeRunner(returncode=creds.SECURITY_NOT_FOUND)).read("a") is None
    assert KeychainSource(runner=FakeRunner(stdout=b"\n")).read("a") is None


def test_other_failures_raise_without_detail():
    with pytest.raises(CredentialError) as e:
        KeychainSource(runner=FakeRunner(returncode=51, stdout=VALUE.encode())).read("a")
    assert "51" in str(e.value) and VALUE not in str(e.value) and "secret detail" not in str(e.value)
    with pytest.raises(CredentialError):
        KeychainSource(runner=FakeRunner(exc=subprocess.TimeoutExpired(["x"], 30))).read("a")
    with pytest.raises(CredentialError):
        KeychainSource(runner=FakeRunner(exc=FileNotFoundError("x"))).read("a")


@pytest.mark.parametrize("bad", ["", "-w", "a\nb", "a\0b", "a\rb"])
def test_bad_account_names(bad):
    run = FakeRunner(stdout=b"x")
    with pytest.raises(ValueError):
        KeychainSource(runner=run).read(bad)
    with pytest.raises(ValueError):
        keychain_add_argv(bad)
    assert run.calls == []


def test_repr_has_no_runner_or_value():
    assert (
        repr(KeychainSource(runner=FakeRunner(stdout=VALUE.encode())))
        == "KeychainSource(service='agent-orchestrator')"
    )


def test_add_argv_prompts_on_the_terminal():
    argv = keychain_add_argv(CLAUDE_TOKEN_ACCOUNT)
    assert argv == [SECURITY, "add-generic-password", "-U", "-s", SERVICE, "-a", CLAUDE_TOKEN_ACCOUNT, "-w"]
    assert argv[-1] == "-w"  # no value: security asks for it


# --------------------------------------------------------------------------- routes


def test_claude_plan_reads_the_setup_token():
    src = DictSource({CLAUDE_TOKEN_ACCOUNT: VALUE})
    cred = credential_for(offering("claude", "claude_plan"), src)
    assert cred.kind == CLAUDE_OAUTH_KIND and cred.value == VALUE
    assert CREDENTIAL_ENV[cred.kind] == "CLAUDE_CODE_OAUTH_TOKEN"
    assert src.asked == [CLAUDE_TOKEN_ACCOUNT]


def test_google_plan_is_the_os_login_without_a_value():
    src = DictSource({})
    cred = credential_for(offering("agy", "google_plan"), src)
    assert cred.kind == "agy_os_login" and cred.value is None
    assert src.asked == []


def test_missing_token_message_points_to_cred_add():
    with pytest.raises(CredentialError, match="orch cred add"):
        credential_for(offering("claude", "claude_plan"), DictSource({}))


@pytest.mark.parametrize("bad", [VALUE + "\n" + VALUE, " " + VALUE, VALUE + "\0"])
def test_malformed_token_is_refused_without_the_value(bad):
    with pytest.raises(CredentialError) as e:
        credential_for(offering("claude", "claude_plan"), DictSource({CLAUDE_TOKEN_ACCOUNT: bad}))
    assert VALUE not in str(e.value)


def test_api_routes_are_off_in_p1a():
    with pytest.raises(CredentialError, match="P3"):
        credential_for(offering("claude", "anthropic_api"), DictSource({}))


def test_route_harness_mismatch():
    with pytest.raises(CredentialError):
        credential_for(offering("agy", "claude_plan"), DictSource({CLAUDE_TOKEN_ACCOUNT: VALUE}))
