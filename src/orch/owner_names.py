"""Names orch uses for the person on this machine (owner decision 4, 2026-12-06).

Two names come from one detected name:

- the launchd label prefix: ``io.github.<login, lowercased>``, else ``local.<computer name>``;
- the author and committer of orch's commits: ``<login> <<login>@users.noreply.github.com>``,
  else ``<computer name> <orch@<computer name>.local>``.

Detection order, each step only when the one before gave nothing usable:

1. ``gh api --hostname github.com user --jq .login``, only when gh is on PATH (no
   terminal: stdin is /dev/null and the runner gives it its own session;
   ``GH_PROMPT_DISABLED=1``; 10 s);
2. ``git config --global --get github.user``;
3. the computer name: macOS ``scutil --get LocalHostName``, else the host name before
   the first dot, lowercased to ``[a-z0-9-]``.

A login must match ``^[A-Za-z0-9-]{1,39}$``. The setup guide detects once, shows the
result (the person may change the label prefix) and stores it in ``<state_root>/setup.json``
(0600, never through a symlink) next to the guide's progress. Nothing personal is in
this repository: values exist only in that local file at runtime. Runners are injected;
tests pass fakes and never run gh.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import socket
import stat
import subprocess
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from orch.gitops import DEFAULT_IDENTITY, CommitIdentity
from orch.launchd import LaunchdError, check_label_prefix
from orch.paths import Paths

__all__ = [
    "SETUP_FILE",
    "LocalNames",
    "OwnerNames",
    "computer_name",
    "detect",
    "github_login",
    "load_commit_identity",
    "load_label_prefix",
    "load_local",
    "local_names_for",
    "read_setup_file",
    "sanitize_computer_name",
    "save_local",
    "write_setup_file",
]

SETUP_FILE = "setup.json"
SETUP_MODE = 0o600
_READ_MAX = 65536
GITHUB_LOGIN_RE = re.compile(r"^[A-Za-z0-9-]{1,39}$")
GITHUB_PREFIX = "io.github."
LOCAL_PREFIX = "local."
NOREPLY_DOMAIN = "users.noreply.github.com"
GH_TIMEOUT_S = 10.0
#: P1a-DEFAULT: time limits of the other two local lookups.
GIT_TIMEOUT_S = 10.0
SCUTIL_TIMEOUT_S = 5.0
SCUTIL = "/usr/sbin/scutil"
#: P1a-DEFAULT: longest computer name kept (``local.`` + name stays within launchd's 64).
COMPUTER_NAME_MAX = 40
#: P1a-DEFAULT: computer name when the host name has nothing usable (all non-ASCII).
FALLBACK_COMPUTER_NAME = "orch-host"
_SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
#: The person's settings gh needs to find its login; nothing else of the environment.
_GH_ENV_KEYS = (
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "GH_CONFIG_DIR",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
)
_GIT_ENV_KEYS = ("PATH", "HOME", "XDG_CONFIG_HOME", "GIT_CONFIG_GLOBAL")

Runner = Callable[..., Any]  # subprocess.run calling convention


@dataclass(frozen=True, slots=True)
class OwnerNames:
    """One detected name. ``kind``: "github" (a GitHub login) or "computer"."""

    kind: str
    name: str
    via: str  # "gh", "git config", "scutil", "hostname" or "fallback"

    @property
    def label_prefix(self) -> str:
        if self.kind == "github":
            return GITHUB_PREFIX + self.name.lower()
        return LOCAL_PREFIX + self.name

    @property
    def identity(self) -> CommitIdentity:
        if self.kind == "github":
            return CommitIdentity(self.name, f"{self.name}@{NOREPLY_DOMAIN}")
        return CommitIdentity(self.name, f"orch@{self.name}.local")


@dataclass(frozen=True, slots=True)
class LocalNames:
    """What setup stored: the names in use and where they came from."""

    kind: str  # of the detected name
    name: str  # the detected name
    label_prefix: str  # may differ from the detected one: the person can change it
    identity: CommitIdentity


def local_names_for(names: OwnerNames, *, label_prefix: str | None = None) -> LocalNames:
    prefix = check_label_prefix(names.label_prefix if label_prefix is None else label_prefix)
    return LocalNames(kind=names.kind, name=names.name, label_prefix=prefix, identity=names.identity)


# --------------------------------------------------------------------------- detection


def _default_run(argv: Any, **kw: Any) -> Any:
    from orch.adapters.detect import run_in_new_group  # kills the whole group on timeout

    return run_in_new_group(argv, **kw)


def _output(run: Runner, argv: list[str], *, env: Mapping[str, str], timeout: float) -> str | None:
    """Stripped stdout of a command that exited 0; None for anything else."""
    try:
        cp = run(
            argv,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=dict(env),
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.SubprocessError, ValueError):
        return None
    if getattr(cp, "returncode", None) != 0:
        return None
    out = getattr(cp, "stdout", None)
    if isinstance(out, bytes):
        out = out.decode("utf-8", "replace")
    return out.strip() if isinstance(out, str) else None


def _login(text: str | None) -> str | None:
    # GitHub logins never start with a hyphen; git config may hold anything.
    if not isinstance(text, str) or not GITHUB_LOGIN_RE.fullmatch(text) or text.startswith("-"):
        return None
    return text


def _tool(which: Callable[..., str | None], name: str, env_path: str) -> str | None:
    found = which(name, path=env_path)
    return found if found and os.path.isabs(found) else None


def github_login(
    *,
    run: Runner | None = None,
    environ: Mapping[str, str] | None = None,
    which: Callable[..., str | None] = shutil.which,
) -> tuple[str, str] | None:
    """(login, via) from gh, else from ``git config --global github.user``; None if neither."""
    run = run or _default_run
    env = dict(os.environ if environ is None else environ)
    env_path = env.get("PATH") or _SYSTEM_PATH
    gh = _tool(which, "gh", env_path)
    if gh is not None:
        gh_env = {k: env[k] for k in _GH_ENV_KEYS if env.get(k)}
        gh_env.setdefault("PATH", env_path)
        gh_env.update(GH_PROMPT_DISABLED="1", GH_NO_UPDATE_NOTIFIER="1", NO_COLOR="1")
        argv = [gh, "api", "--hostname", "github.com", "user", "--jq", ".login"]
        login = _login(_output(run, argv, env=gh_env, timeout=GH_TIMEOUT_S))
        if login is not None:
            return login, "gh"
    git = _tool(which, "git", env_path)
    if git is not None:
        git_env = {k: env[k] for k in _GIT_ENV_KEYS if env.get(k)}
        git_env.setdefault("PATH", env_path)
        git_env.update(GIT_CONFIG_NOSYSTEM="1", LC_ALL="C", GIT_TERMINAL_PROMPT="0")
        argv = [git, "config", "--global", "--get", "github.user"]
        login = _login(_output(run, argv, env=git_env, timeout=GIT_TIMEOUT_S))
        if login is not None:
            return login, "git config"
    return None


def sanitize_computer_name(raw: str) -> str:
    """Lowercase ``[a-z0-9-]``, runs of anything else as one hyphen, no hyphen at the ends."""
    name = re.sub(r"[^a-z0-9-]+", "-", raw.strip().lower())
    name = re.sub(r"-{2,}", "-", name).strip("-")
    return name[:COMPUTER_NAME_MAX].strip("-")


def computer_name(
    *,
    run: Runner | None = None,
    platform: str = sys.platform,
    hostname: Callable[[], str] = socket.gethostname,
) -> tuple[str, str]:
    """(name, via): macOS LocalHostName, else the host name before the first dot."""
    if platform == "darwin":
        out = _output(
            run or _default_run,
            [SCUTIL, "--get", "LocalHostName"],
            env={"PATH": _SYSTEM_PATH, "LC_ALL": "C"},
            timeout=SCUTIL_TIMEOUT_S,
        )
        name = sanitize_computer_name(out or "")
        if name:
            return name, "scutil"
    try:
        raw = hostname()
    except OSError:
        raw = ""
    name = sanitize_computer_name(raw.split(".", 1)[0])
    if name:
        return name, "hostname"
    return FALLBACK_COMPUTER_NAME, "fallback"


def detect(
    *,
    run: Runner | None = None,
    environ: Mapping[str, str] | None = None,
    which: Callable[..., str | None] = shutil.which,
    platform: str = sys.platform,
    hostname: Callable[[], str] = socket.gethostname,
) -> OwnerNames:
    """The GitHub login if one is found, else the computer name (module docstring)."""
    found = github_login(run=run, environ=environ, which=which)
    if found is not None:
        return OwnerNames(kind="github", name=found[0], via=found[1])
    name, via = computer_name(run=run, platform=platform, hostname=hostname)
    return OwnerNames(kind="computer", name=name, via=via)


# --------------------------------------------------------------------------- the local file


def _setup_path(paths: Paths) -> Path:
    return paths.state_root / SETUP_FILE


def read_setup_file(paths: Paths) -> dict[str, Any]:
    """The setup file as a dict; a missing, unreadable, odd or symlinked file is {}."""
    try:
        fd = os.open(_setup_path(paths), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except OSError:
        return {}
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return {}
        data = os.read(fd, _READ_MAX)
    except OSError:
        return {}
    finally:
        os.close(fd)
    try:
        obj = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return {}
    return obj if isinstance(obj, dict) else {}


def write_setup_file(paths: Paths, obj: Mapping[str, Any]) -> None:
    """Write the setup file atomically, 0600, never through a symlink."""
    final = _setup_path(paths)
    tmp = paths.state_root / f".{SETUP_FILE}.{os.getpid()}.tmp"
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    data = json.dumps(dict(obj), sort_keys=True)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, SETUP_MODE)
    try:
        os.fchmod(fd, SETUP_MODE)
        os.write(fd, (data + "\n").encode("utf-8"))
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, final)


def _parse_local(obj: Any) -> LocalNames | None:
    if not isinstance(obj, dict):
        return None
    kind, name = obj.get("kind"), obj.get("name")
    if kind == "github":
        if _login(name) is None:
            return None
    elif kind != "computer" or not isinstance(name, str) or not name or sanitize_computer_name(name) != name:
        return None
    try:
        prefix = check_label_prefix(obj.get("label_prefix"))  # type: ignore[arg-type]
        identity = CommitIdentity(obj.get("commit_name"), obj.get("commit_email"))  # type: ignore[arg-type]
    except (LaunchdError, ValueError, TypeError):
        return None
    return LocalNames(kind=kind, name=name, label_prefix=prefix, identity=identity)


def load_local(paths: Paths) -> LocalNames | None:
    """The names setup stored, or None (missing, unreadable or invalid)."""
    obj = read_setup_file(paths)
    if obj.get("v") != 1:
        return None
    return _parse_local(obj.get("names"))


def save_local(paths: Paths, names: LocalNames) -> None:
    """Store ``names`` in the setup file, keeping the guide's progress."""
    obj = read_setup_file(paths)
    if obj.get("v") != 1:
        obj = {"v": 1}
    obj["names"] = {
        "kind": names.kind,
        "name": names.name,
        "label_prefix": check_label_prefix(names.label_prefix),
        "commit_name": names.identity.name,
        "commit_email": names.identity.email,
    }
    write_setup_file(paths, obj)


def load_label_prefix(paths: Paths) -> str | None:
    local = load_local(paths)
    return local.label_prefix if local is not None else None


def load_commit_identity(paths: Paths) -> CommitIdentity:
    """The stored commit identity, else ``gitops.DEFAULT_IDENTITY`` (MANAGER_NAME/EMAIL)."""
    local = load_local(paths)
    return local.identity if local is not None else DEFAULT_IDENTITY
