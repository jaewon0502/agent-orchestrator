"""Directory and file layout (DESIGN §19.1).

Both roots are mode 0700 and never inside a target repository (§9.3). Workers
get read-deny rules on both, except their own ``worktrees/<attempt_id>/``
(§19.1, enforced by the adapters' ``protected_dirs``).

``ORCH_CONFIG_HOME`` and ``ORCH_STATE_HOME`` override the roots, for tests and
for a second install on the same machine.
"""

from __future__ import annotations

import os
import stat
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path

CONFIG_ENV = "ORCH_CONFIG_HOME"
STATE_ENV = "ORCH_STATE_HOME"

CONTROL_FILES = ("policy.toml", "routes.toml", "hosts.toml", "aliases.toml")


class RootNotOwned(PermissionError):
    """A config or state root exists but belongs to another user (DN-37): the manager does
    not start on it. ``message_ko`` is for the person."""

    def __init__(self, root: Path, which: str) -> None:
        super().__init__(f"{which} root is owned by another user: {root}")
        self.root = root
        self.message_ko = (
            f"{'설정' if which == 'config' else '상태'} 폴더 {root} 의 주인이 이 사용자가 아닙니다. "
            "orch는 다른 사용자의 폴더로 시작하지 않습니다. 폴더를 지우거나 주인을 바꾸세요."
        )


@dataclass(frozen=True)
class Paths:
    config_root: Path  # ~/.config/agent-orchestrator
    state_root: Path  # ~/.local/state/agent-orchestrator

    @classmethod
    def default(cls, env: Mapping[str, str] | None = None) -> Paths:
        env = os.environ if env is None else env
        home = Path(env.get("HOME") or Path.home())
        config = env.get(CONFIG_ENV) or str(home / ".config" / "agent-orchestrator")
        state = env.get(STATE_ENV) or str(home / ".local" / "state" / "agent-orchestrator")
        return cls(Path(config).expanduser().absolute(), Path(state).expanduser().absolute())

    # -- config (the person edits these; applied only via `orch policy apply`)
    @property
    def control(self) -> Path:
        return self.config_root / "control"

    def control_file(self, name: str) -> Path:
        return self.control / name

    @property
    def rubrics(self) -> Path:
        return self.control / "rubrics"

    # -- state (manager only)
    @property
    def db(self) -> Path:
        return self.state_root / "orch.db"

    @property
    def manager_lock(self) -> Path:
        return self.state_root / "manager.lock"

    @property
    def heartbeat(self) -> Path:
        return self.state_root / "heartbeat"

    @property
    def stop_request(self) -> Path:
        """Left by `orch stop` when the manager does not answer (§11.2)."""
        return self.state_root / "stop-request"

    @property
    def human_socket(self) -> Path:
        return self.state_root / "sockets" / "human" / "orch.sock"

    @property
    def worker_socket(self) -> Path:
        return self.state_root / "sockets" / "worker" / "wrk.sock"

    def canonical_repo(self, repo_id: str) -> Path:
        return self.state_root / "repos" / f"{repo_id}.git"

    def worktree(self, attempt_id: str) -> Path:
        return self.state_root / "worktrees" / attempt_id

    def attempt_dir(self, attempt_id: str) -> Path:
        """Per-attempt HOME, TMPDIR and adapter state, outside the worktree."""
        return self.state_root / "attempts" / attempt_id

    @property
    def artifacts(self) -> Path:
        return self.state_root / "artifacts"

    @property
    def exports(self) -> Path:
        return self.state_root / "exports"

    @property
    def logs(self) -> Path:
        return self.state_root / "logs"

    @property
    def ssh_control_dir(self) -> Path:
        """ControlMaster socket dir. Kept short on purpose: a macOS socket path is at most
        104 bytes and ssh appends about 62 (``/ssh-`` + hash + random suffix), so it cannot
        live under the state root. The runner checks owner and mode 0700 before use."""
        return Path("/tmp") / f"orch-{os.getuid()}-ssh"

    @property
    def cli_store(self) -> Path:
        """orch's own copies of the agent CLIs, one dir per harness (``orch.cliver``)."""
        return self.state_root / "cli"

    def cli_dir(self, harness: str) -> Path:
        """``<version>/<exe>`` copies and ``state.json`` of one harness (``orch.cliver``)."""
        return self.cli_store / harness

    @property
    def agy_homes(self) -> Path:
        """Parent of agy's login homes (owner decision 2026-12-07, §6.3): agy 1.5.25 keeps
        its login under HOME, so agy runs with HOME set to one of these, never the
        person's HOME and never a fresh per-attempt HOME."""
        return self.state_root / "agy-homes"

    def agy_home(self, n: int) -> Path:
        """Login home ``n`` (1, 2, ...): ``agy-homes/<n>``. The person logs in once per home
        (``orch-p0 agy-login --home n``); one agy process uses a home at a time (per_home)."""
        if isinstance(n, bool) or not isinstance(n, int) or n < 1:
            raise ValueError(f"agy login home number must be 1 or more, not {n!r}")
        return self.agy_homes / str(n)

    def agy_login_homes(self, count: int) -> tuple[Path, ...]:
        """Login homes 1..``count`` (policy ``[agy] login_homes``, P1a-DEFAULT 1)."""
        return tuple(self.agy_home(i) for i in range(1, max(1, count) + 1))

    @property
    def git_config(self) -> Path:
        """Manager-owned GIT_CONFIG_GLOBAL without credential.helper (§7.1, §7.2)."""
        return self.state_root / "gitconfig"

    def private_dirs(self) -> tuple[Path, ...]:
        """Directories `orch init` creates with mode 0700."""
        return (
            self.config_root,
            self.control,
            self.rubrics,
            self.state_root,
            self.human_socket.parent.parent,
            self.human_socket.parent,
            self.worker_socket.parent,
            self.state_root / "repos",
            self.state_root / "worktrees",
            self.state_root / "attempts",
            self.cli_store,
            self.agy_homes,
            self.artifacts,
            self.exports,
            self.logs,
        )

    def private_dir_kind(self, d: Path) -> str:
        """``d`` named relative to its root ("state_root/worktrees"), for events that must
        not carry the full path of a private directory (DN-37)."""
        for name, root in (("config_root", self.config_root), ("state_root", self.state_root)):
            if d == root:
                return name
            if d.is_relative_to(root):
                return f"{name}/{d.relative_to(root).as_posix()}"
        return "other"

    def check_root_owner(self, uid: int | None = None) -> None:
        """Raise ``RootNotOwned`` when an existing root (or what a symlink root points to)
        belongs to another user than ``uid`` (default: this process's)."""
        uid = os.getuid() if uid is None else uid
        for which, root in (("config", self.config_root), ("state", self.state_root)):
            try:
                owners = {os.lstat(root).st_uid, os.stat(root).st_uid}
            except FileNotFoundError:
                continue
            if owners != {uid}:
                raise RootNotOwned(root, which)

    def tighten_private_dirs(self, uid: int | None = None) -> tuple[list[tuple[Path, int]], list[Path]]:
        """Set every existing ``private_dirs`` entry open to group or others back to 0700
        (DN-37). Returns ((dir, old mode) tightened, dirs left alone): a symlink, a
        non-directory, another user's directory or a failed chmod is never changed."""
        uid = os.getuid() if uid is None else uid
        tightened: list[tuple[Path, int]] = []
        refused: list[Path] = []
        for d in self.private_dirs():
            try:
                st = os.lstat(d)
            except FileNotFoundError:
                continue
            mode = stat.S_IMODE(st.st_mode)
            if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid:
                refused.append(d)
            elif mode & 0o077:
                try:
                    os.chmod(d, 0o700, follow_symlinks=False)
                except (NotImplementedError, OSError):
                    try:
                        os.chmod(d, 0o700)  # platforms without lchmod; lstat said it is a dir
                    except OSError:
                        refused.append(d)
                        continue
                tightened.append((d, mode))
        return tightened, refused

    def ensure_ssh_control_dir(self) -> Path:
        """Create ``ssh_control_dir`` (0700) and refuse one we do not own.

        /tmp is shared: another local user could plant the directory or a symlink
        there to read or hijack the ControlMaster socket.
        """
        d = self.ssh_control_dir
        try:
            d.mkdir(mode=0o700)
        except FileExistsError:
            pass
        st = os.lstat(d)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid() or stat.S_IMODE(st.st_mode) != 0o700:
            raise PermissionError(f"ssh control dir is not a private directory of this user: {d}")
        return d

    def ensure(self) -> None:
        """Create missing directories with mode 0700. Never loosens an existing one."""
        for d in self.private_dirs():
            d.mkdir(mode=0o700, parents=True, exist_ok=True)
