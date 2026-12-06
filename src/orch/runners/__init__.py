"""R2 execution backends (DESIGN §7.1 R2, §8.1, §14 P1a, §17.1).

``docker_local`` (Docker on the Mac, enabled explicitly in hosts.toml) and a
minimal ``docker_remote`` (one pre-provisioned VM over ssh). No config value
can select an unisolated runner: callers construct one of these backends.
"""

from orch.runners.base import CommandResult, R2Backend, R2Job, R2Result, Runner, subprocess_exec
from orch.runners.docker import DockerLocalBackend
from orch.runners.remote import RemoteDockerBackend

__all__ = [
    "CommandResult",
    "DockerLocalBackend",
    "R2Backend",
    "R2Job",
    "R2Result",
    "RemoteDockerBackend",
    "Runner",
    "subprocess_exec",
]
