"""The one LLM credential a worker gets (DESIGN §6.3, §2.1, §14 P1a `orch cred add`).

The manager keeps no secret in its own environment and reads the keychain when
it needs a value (§2.1). Routes in P1a:

- ``claude_plan``: the ``claude setup-token`` OAuth token, stored in the login
  keychain under service ``agent-orchestrator``, account ``claude-setup-token``,
  delivered as the Claude adapter's ``claude_oauth_token`` kind
  (``CLAUDE_CODE_OAUTH_TOKEN``).
- ``google_plan``: the OS user's own agy login (``agy_os_login``), no value.

``keychain_add_argv`` is the command `orch cred add` runs on the person's
terminal: ``security`` prompts for the token itself, so it never passes
through orch, its argv or its logs. Values are never logged or put in errors.
"""

from __future__ import annotations

import re
import subprocess
from collections.abc import Callable, Sequence
from typing import Protocol

from orch.adapters import agy as agy_adapter
from orch.adapters import claude as claude_adapter
from orch.adapters.base import Credential
from orch.model import Offering

SERVICE = "agent-orchestrator"
#: Keychain account of the Claude setup-token (§6.3).
CLAUDE_TOKEN_ACCOUNT = "claude-setup-token"
#: Absolute path: a PATH entry cannot stand in for ``security``.
SECURITY = "/usr/bin/security"
#: ``security`` exit status when the item does not exist (errSecItemNotFound).
SECURITY_NOT_FOUND = 44
TIMEOUT_S = 30.0

#: Credential kinds as the adapters expect them.
CLAUDE_OAUTH_KIND = "claude_oauth_token"
AGY_LOGIN_KIND = agy_adapter.CREDENTIAL_KIND
if CLAUDE_OAUTH_KIND not in claude_adapter.CREDENTIAL_ENV:  # the Claude adapter's own key
    raise ImportError(f"claude adapter no longer accepts {CLAUDE_OAUTH_KIND!r}")

#: P1a routes -> (harness, credential kind, keychain account or None).
ROUTES: dict[str, tuple[str, str, str | None]] = {
    "claude_plan": ("claude", CLAUDE_OAUTH_KIND, CLAUDE_TOKEN_ACCOUNT),
    "google_plan": ("agy", AGY_LOGIN_KIND, None),
}


#: DN-10 (a): shapes of what sits in the setup-token's keychain item, from ``orch.redact``'s
#: ``anthropic_oauth_token`` and ``anthropic_api_key`` patterns (whole value, no context).
SETUP_TOKEN_SHAPE = re.compile(r"sk-ant-o(?:at|rt)\d{2}-[A-Za-z0-9_\-]{20,}")
API_KEY_SHAPE = re.compile(r"sk-ant-(?:api|admin)\d{2}-[A-Za-z0-9_\-]{20,}")
API_KEY_REFUSED_KO = (
    "키체인의 Claude 토큰 자리에 API 키(sk-ant-api·sk-ant-admin)가 있습니다. "
    "claude_plan은 `claude setup-token`이 만든 토큰만 씁니다. 다시 넣으세요 (orch cred add)."
)


def token_shape(value: str) -> str:
    """``setup_token`` (``claude setup-token``'s OAuth token), ``api_key`` (an Anthropic API
    or admin key, refused for claude_plan) or ``unknown`` (accepted with a warning: the
    token format may change). Never put the value itself anywhere."""
    if SETUP_TOKEN_SHAPE.fullmatch(value):
        return "setup_token"
    if API_KEY_SHAPE.fullmatch(value):
        return "api_key"
    return "unknown"


class CredentialError(Exception):
    """No usable credential. The message is short Korean for the person, never a value."""


class CredentialReadError(CredentialError):
    """The keychain could not be read this time (``security`` failed, timed out or could
    not start: a locked keychain, an access dialog). Unlike a missing or malformed
    token it may pass by itself, so callers retry later instead of turning the
    offering off."""


class CredentialSource(Protocol):
    def read(self, account: str) -> str | None:
        """The secret stored for ``account``; None when there is none."""
        ...


Runner = Callable[[Sequence[str]], "subprocess.CompletedProcess[bytes]"]


def _run(argv: Sequence[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        list(argv),
        capture_output=True,
        timeout=TIMEOUT_S,
        stdin=subprocess.DEVNULL,
        env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
        check=False,
    )


class KeychainSource:
    """macOS login keychain through ``security find-generic-password -w`` (§2.1, §6.3).

    ``runner`` is injectable; tests pass a fake and never call the real ``security``.
    """

    def __init__(self, service: str = SERVICE, runner: Runner | None = None) -> None:
        self.service = service
        self._runner = runner or _run

    def __repr__(self) -> str:
        return f"KeychainSource(service={self.service!r})"

    def read_argv(self, account: str) -> list[str]:
        return [SECURITY, "find-generic-password", "-s", self.service, "-a", _account(account), "-w"]

    def exists_argv(self, account: str) -> list[str]:
        """Without ``-w``: the item's attributes only, never the secret (DN-10 b)."""
        return [SECURITY, "find-generic-password", "-s", self.service, "-a", _account(account)]

    def exists(self, account: str) -> bool:
        """Whether the keychain item is there; ``CredentialReadError`` when it cannot tell."""
        try:
            res = self._runner(self.exists_argv(account))
        except (OSError, subprocess.SubprocessError) as e:
            raise CredentialReadError(f"키체인을 읽지 못했습니다: {type(e).__name__}") from None
        if res.returncode == SECURITY_NOT_FOUND:
            return False
        if res.returncode != 0:
            raise CredentialReadError(f"키체인을 읽지 못했습니다 (security 종료 코드 {res.returncode})")
        return True

    def read(self, account: str) -> str | None:
        try:
            res = self._runner(self.read_argv(account))
        except (OSError, subprocess.SubprocessError) as e:
            raise CredentialReadError(f"키체인을 읽지 못했습니다: {type(e).__name__}") from None
        if res.returncode == SECURITY_NOT_FOUND:
            return None
        if res.returncode != 0:
            # stderr is not shown: it is security's own message, but keep errors value-free.
            raise CredentialReadError(f"키체인을 읽지 못했습니다 (security 종료 코드 {res.returncode})")
        value = res.stdout.decode("utf-8", "replace").rstrip("\r\n")
        return value or None


def _account(account: str) -> str:
    if not account or account.startswith("-") or any(c in account for c in "\0\n\r"):
        raise ValueError(f"bad keychain account name: {account!r}")
    return account


def keychain_add_argv(account: str, *, service: str = SERVICE) -> list[str]:
    """``security add-generic-password -U -s <service> -a <account> -w``.

    ``-w`` comes last with no value, so ``security`` asks for the secret on the
    person's terminal (security(1): "Put at end of command to be prompted"); the
    token never passes through orch. ``-U`` replaces an existing item.
    """
    return [SECURITY, "add-generic-password", "-U", "-s", service, "-a", _account(account), "-w"]


def credential_for(offering: Offering, source: CredentialSource) -> Credential:
    """The one credential for ``offering``'s route (§6.3).

    Raises ``CredentialError`` (Korean message) when the route is not usable in
    P1a or its secret is missing, ``CredentialReadError`` when the keychain could
    not be read this time.
    """
    route = ROUTES.get(offering.route)
    if route is None:
        raise CredentialError(f"{offering.route} 경로는 아직 꺼 둠 (P3)")
    harness, kind, account = route
    if offering.harness != harness:
        raise CredentialError(f"{offering.route} 경로는 {harness} 전용입니다 ({offering.harness} 아님)")
    if account is None:
        return Credential(kind=kind)
    value = source.read(account)
    if not value:
        raise CredentialError("Claude 토큰이 키체인에 없습니다. 홈 화면에서 토큰을 넣으세요 (orch cred add).")
    if any(c in value for c in "\0\n\r") or value != value.strip():
        raise CredentialError("키체인의 Claude 토큰 형식이 이상합니다. 다시 넣으세요 (orch cred add).")
    if token_shape(value) == "api_key":  # DN-10 (a); an unknown shape passes (the manager warns)
        raise CredentialError(API_KEY_REFUSED_KO)
    return Credential(kind=kind, value=value)
