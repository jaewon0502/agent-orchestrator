"""Read one secret from the macOS keychain for a confirmed paid P0 check (DESIGN §19.1, §6.3).

Secrets live in the login keychain under the service ``agent-orchestrator``
(§19.1). The only reader is ``security find-generic-password -s <service>
-a <account> -w``. Callers must pass ``confirmed_paid=True``: this module is used
only by a paid check after the ``--confirm-paid-tests`` gate (§19.4 item 2).
Tests inject a fake reader and never reach ``security``.

The value is never printed, logged or put in an exception message; the
returned ``Credential`` hides it from ``repr``.
"""

from __future__ import annotations

import subprocess
import sys
from collections.abc import Callable
from typing import Any

from orch.adapters.base import Credential

SERVICE = "agent-orchestrator"
SECURITY = "/usr/bin/security"
#: Keychain account of the Claude ``setup-token`` (§1.18, §6.3). Chosen here; the
#: user stores it once with ``security add-generic-password -s agent-orchestrator
#: -a claude-setup-token -w`` (prompting for the value).
CLAUDE_SETUP_TOKEN_ACCOUNT = "claude-setup-token"
TIMEOUT_S = 60.0  # the keychain may show an access prompt
#: ``security`` exit status when no item matches.
_NOT_FOUND = 44

Runner = Callable[..., Any]


class KeychainError(RuntimeError):
    """No usable keychain item. The message never holds the secret."""


def read_generic_password(
    account: str,
    *,
    confirmed_paid: bool,
    service: str = SERVICE,
    run: Runner = subprocess.run,
    timeout: float = TIMEOUT_S,
) -> str:
    """The password of the generic keychain item (``service``, ``account``)."""
    if confirmed_paid is not True:
        raise PermissionError("keychain is read only for a confirmed paid check (§19.4)")
    if sys.platform != "darwin" and run is subprocess.run:
        raise KeychainError("the macOS keychain is only available on macOS")
    argv = [SECURITY, "find-generic-password", "-s", service, "-a", account, "-w"]
    try:
        cp = run(
            argv,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as e:
        raise KeychainError(f"security did not answer in {timeout:g}s") from e
    except OSError as e:
        raise KeychainError(f"security could not run: {type(e).__name__}") from e
    if cp.returncode == _NOT_FOUND:
        raise KeychainError(f"no keychain item: service {service!r}, account {account!r}")
    if cp.returncode != 0:
        # stdout/stderr are not shown: they could hold part of a secret.
        raise KeychainError(f"security exited {cp.returncode} for service {service!r}, account {account!r}")
    out = cp.stdout
    value = (out.decode("utf-8", "replace") if isinstance(out, bytes) else str(out or "")).rstrip("\r\n")
    if not value:
        raise KeychainError(f"empty keychain item: service {service!r}, account {account!r}")
    return value


def read_credential(
    kind: str,
    account: str,
    *,
    confirmed_paid: bool,
    reader: Callable[..., str] = read_generic_password,
) -> Credential:
    """``Credential(kind, value)`` from the keychain item ``account``."""
    return Credential(kind=kind, value=reader(account, confirmed_paid=confirmed_paid))
