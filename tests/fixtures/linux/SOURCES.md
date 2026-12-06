# Linux measurement fixtures (synthetic)

All trees here are **synthetic**: hand-written fake `/proc` and `/sys/fs/cgroup`
roots that follow the kernel's documented file formats. None is a recording.
After the paid P0 run on the remote VM (DESIGN §14 P0, §17.2), recorded trees
from the measuring account replace them. Values are invented but kept internally
consistent (per-CPU lines sum to the `cpu` line; in cgroups `anon + file + kernel`
equals `memory.current`, `inactive_* + active_*` equals `anon`/`file`).

Format references (Linux kernel source tree, `Documentation/`):

- `/proc/meminfo`, `/proc/vmstat`, `/proc/stat`, `/proc/loadavg`:
  `filesystems/proc.rst` ("meminfo", "/proc/stat", "loadavg" sections).
- `/proc/pressure/{memory,cpu,io}`: `accounting/psi.rst` ("Pressure interface").
  The CPU `full` line exists only from kernel 5.13 on.
- cgroup v2 files (`memory.current`, `memory.peak`, `memory.high`, `memory.max`,
  `memory.events`, `memory.stat`, `pids.current`): `admin-guide/cgroup-v2.rst`
  ("Memory Interface Files", "PID Interface Files"). `memory.peak` exists from
  5.19, `oom_group_kill` in `memory.events` from 5.17.

| Tree | Modeled on | What it exercises |
|---|---|---|
| `synthetic_k6_8/` | Ubuntu 24.04-like cloud VM, kernel 6.8, 16 GiB, 4 vCPU, no swap | Full PSI incl. CPU `full`; two worker services as `systemd-run` creates them (`system.slice/orch-w1.service` with `MemoryHigh`/`MemoryMax` and `memory.events high 12`; `orch-w2.service` with no limits, `max`). Quiet host: no stop signals. |
| `synthetic_k5_10/` | Debian 11-like VM, kernel 5.10, 8 GiB, 2 vCPU, 2 GiB swap | CPU PSI **without** a `full` line; cgroup **without** `memory.peak` and without `oom_group_kill`; host under memory pressure (PSI memory some 6.2, full 0.8), `oom_kill 3`, CPU steal. |
| `synthetic_container/` | View from inside a Docker container on cgroup v2 (host 64 GiB, container limit 4 GiB) | `/proc/meminfo` shows the host; the cgroup namespace root carries the limit (§17.2 "container: cgroup based"). PSI, `stat`, `vmstat`, `loadavg` are left out on purpose to test missing files. |
