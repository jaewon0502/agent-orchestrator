"""Linux host measurement: pure parsers and a file sampler (DESIGN §17.2, §17.3).

Used locally (every 2 s) and on remote VMs (every 5 s, §17.2). The sampler only
reads files under an injectable ``root`` (``/proc``, ``/sys/fs/cgroup``), so tests
point it at a fake tree and it never shells out. The files read are world-readable,
so it runs under a measuring account that is not a worker account (§17.1: workers
must not be able to forge measurements). This module is stdlib-only and imports
nothing from ``orch``, so it can also be copied to a VM and run on its own.

Units: memory and disk in bytes, CPU in cumulative USER_HZ jiffies, PSI ``avg*`` in
percent and PSI ``total`` in cumulative microseconds.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

#: PSI file content: {"some": {"avg10", "avg60", "avg300", "total"}, "full": {...}}.
#: "full" is absent for cpu on kernels before 5.13.
type Psi = dict[str, dict[str, float]]

CGROUP_MOUNT = Path("sys/fs/cgroup")  # relative to the sampler root

# Admission and shedding thresholds on PSI avg10, in percent (§17.3, §17.5).
# P0-CONFIRM: §17.3 gives the thresholds but no averaging window; avg10 is used here
# (most responsive). Check against avg60 in the 24 h VM record before P1 admission.
PSI_MEMORY_SOME_ADMIT = 5.0  # §17.3: admit only if memory some < 5 %
PSI_MEMORY_FULL_ADMIT = 0.5  # §17.3: admit only if memory full < 0.5 %
PSI_MEMORY_FULL_SHED = 5.0  # §17.5 stage 3: full 5 % held for 30 s (caller tracks the 30 s)
PSI_CPU_SOME_ADMIT = 20.0  # §17.3: Linux CPU admission needs cpu some < 20 %

# Stable codes that start every early_stop_signals() reason ("<code>: <detail>").
SIG_CGROUP_HIGH = "cgroup_high"
SIG_CGROUP_MAX = "cgroup_max"
SIG_CGROUP_OOM_KILL = "cgroup_oom_kill"
SIG_OOM_KILL = "oom_kill"
SIG_PSI_MEMORY_FULL_SHED = "psi_memory_full_shed"
SIG_PSI_MEMORY_SOME = "psi_memory_some"
SIG_PSI_MEMORY_FULL = "psi_memory_full"
SIG_PSI_CPU_SOME = "psi_cpu_some"

_CPU_FIELDS = ("user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal", "guest", "guest_nice")
_PSI_KEYS = ("avg10", "avg60", "avg300", "total")
_GLOB_CHARS = frozenset("*?[")


# --------------------------------------------------------------------------- parsers


def _parse_kv_ints(text: str) -> dict[str, int]:
    """``key value`` lines (vmstat, memory.events, memory.stat). Bad lines are skipped."""
    out: dict[str, int] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) != 2:
            continue
        try:
            out[parts[0]] = int(parts[1])
        except ValueError:
            continue
    return out


def parse_meminfo(text: str) -> dict[str, int]:
    """/proc/meminfo -> {key: value}. ``kB`` values become bytes; unitless ones
    (``HugePages_*``) stay counts."""
    out: dict[str, int] = {}
    for line in text.splitlines():
        key, sep, rest = line.partition(":")
        fields = rest.split()
        if not sep or not fields:
            continue
        try:
            value = int(fields[0])
        except ValueError:
            continue
        if len(fields) > 1 and fields[1] == "kB":
            value *= 1024
        out[key.strip()] = value
    return out


def parse_psi(text: str) -> Psi:
    """/proc/pressure/* or <cgroup>/*.pressure -> {"some": {...}, "full": {...}}.

    Lines that are missing (cpu "full" before 5.13) are simply absent."""
    out: Psi = {}
    for line in text.splitlines():
        kind, _, rest = line.strip().partition(" ")
        if kind not in ("some", "full"):
            continue
        values: dict[str, float] = {}
        for item in rest.split():
            key, sep, raw = item.partition("=")
            if not sep:
                continue
            try:
                values[key] = int(raw) if key == "total" else float(raw)
            except ValueError:
                continue
        if values:
            out[kind] = values
    return out


def parse_vmstat(text: str) -> dict[str, int]:
    """/proc/vmstat -> {counter: value}. ``oom_kill`` (4.13+) counts every OOM kill,
    including kills inside a memory cgroup."""
    return _parse_kv_ints(text)


@dataclass(frozen=True, kw_only=True)
class CpuTimes:
    """The aggregate ``cpu`` line of /proc/stat, cumulative jiffies."""

    user: int = 0
    nice: int = 0
    system: int = 0
    idle: int = 0
    iowait: int = 0
    irq: int = 0
    softirq: int = 0
    steal: int = 0
    guest: int = 0  # already included in user
    guest_nice: int = 0  # already included in nice

    @property
    def total(self) -> int:
        """All time, without guest/guest_nice (the kernel counts them in user/nice)."""
        busy = self.user + self.nice + self.system + self.irq + self.softirq + self.steal
        return busy + self.idle + self.iowait


def parse_proc_stat_cpu(text: str) -> CpuTimes | None:
    """The aggregate ``cpu`` line of /proc/stat. Short lines (old kernels) pad with 0."""
    for line in text.splitlines():
        parts = line.split()
        if not parts or parts[0] != "cpu":
            continue
        try:
            nums = [int(p) for p in parts[1 : 1 + len(_CPU_FIELDS)]]
        except ValueError:
            return None
        nums += [0] * (len(_CPU_FIELDS) - len(nums))
        return CpuTimes(**dict(zip(_CPU_FIELDS, nums, strict=True)))
    return None


_CPU_N = re.compile(r"cpu\d+\s")


def parse_proc_stat_ncpu(text: str) -> int | None:
    """Online CPUs = number of ``cpuN`` lines in /proc/stat.

    This is the host view; a container's cpu.max quota is not applied."""
    n = sum(1 for line in text.splitlines() if _CPU_N.match(line))
    return n or None


def steal_fraction(prev: CpuTimes, cur: CpuTimes) -> float | None:
    """Share of CPU time stolen by the hypervisor between two samples (§17.1 proxy
    when the parent host cannot be measured; thresholds are set in P1c).

    None when time did not advance or counters went backwards (reboot)."""
    elapsed = cur.total - prev.total
    stolen = cur.steal - prev.steal
    if elapsed <= 0 or stolen < 0:
        return None
    return stolen / elapsed


def parse_loadavg(text: str) -> dict[str, float]:
    """/proc/loadavg -> {load1, load5, load15, running, tasks}. Empty on bad input.

    ``tasks`` counts kernel scheduling entities (processes and threads)."""
    parts = text.split()
    if len(parts) < 4:
        return {}
    running, sep, tasks = parts[3].partition("/")
    try:
        out: dict[str, float] = {
            "load1": float(parts[0]),
            "load5": float(parts[1]),
            "load15": float(parts[2]),
        }
        if sep:
            out["running"] = int(running)
            out["tasks"] = int(tasks)
    except ValueError:
        return {}
    return out


def parse_memory_events(text: str) -> dict[str, int]:
    """cgroup v2 memory.events -> {low, high, max, oom, oom_kill, oom_group_kill (5.17+)}.

    Hierarchical: counts include descendant cgroups."""
    return _parse_kv_ints(text)


def parse_memory_stat(text: str) -> dict[str, int]:
    """cgroup v2 memory.stat -> {anon, file, inactive_file, ...} in bytes (counters
    such as pgfault are counts)."""
    return _parse_kv_ints(text)


# --------------------------------------------------------------------------- cgroups


@dataclass(frozen=True, kw_only=True)
class CgroupSample:
    """One cgroup v2 directory (a worker service, §17.2). None = file missing.

    ``memory_high``/``memory_max`` are None both for "max" (no limit) and when
    missing. ``anon`` is kept apart from ``memory_current`` because the latter
    includes page cache (§17.2)."""

    memory_current: int | None = None
    memory_peak: int | None = None  # memory.peak exists from kernel 5.19
    memory_high: int | None = None
    memory_max: int | None = None
    events: dict[str, int] = field(default_factory=dict)
    anon: int | None = None
    file: int | None = None
    inactive_file: int | None = None
    pids_current: int | None = None


def _read(path: Path) -> str | None:
    """File text, or None when missing or unreadable (also PSI disabled: EOPNOTSUPP)."""
    try:
        return path.read_text(encoding="ascii", errors="replace")
    except (OSError, ValueError):
        return None


def _read_int(path: Path) -> int | None:
    text = _read(path)
    if text is None:
        return None
    try:
        return int(text.strip())
    except ValueError:
        return None


def _read_limit(path: Path) -> int | None:
    """memory.high / memory.max: "max" (no limit) -> None."""
    text = _read(path)
    if text is None or text.strip() == "max":
        return None
    try:
        return int(text.strip())
    except ValueError:
        return None


def read_cgroup(path: Path | str) -> CgroupSample | None:
    """Read one cgroup v2 directory. None when the directory does not exist (the
    worker service already ended)."""
    path = Path(path)
    if not path.is_dir():
        return None
    stat = parse_memory_stat(_read(path / "memory.stat") or "")
    return CgroupSample(
        memory_current=_read_int(path / "memory.current"),
        memory_peak=_read_int(path / "memory.peak"),
        memory_high=_read_limit(path / "memory.high"),
        memory_max=_read_limit(path / "memory.max"),
        events=parse_memory_events(_read(path / "memory.events") or ""),
        anon=stat.get("anon"),
        file=stat.get("file"),
        inactive_file=stat.get("inactive_file"),
        pids_current=_read_int(path / "pids.current"),
    )


def container_mem_available(cgroup: CgroupSample, host_meminfo: Mapping[str, int]) -> int | None:
    """MemAvailable as seen from inside a cgroup (§17.2 "container: cgroup based").

    /proc/meminfo inside a container shows the host, so the cgroup limit is applied::

        inside    = memory.max - memory.current + inactive_file   (clamped to [0, memory.max])
        available = min(host MemAvailable, inside)

    ``inactive_file`` is the page cache the kernel reclaims first; it is a lower
    bound on reclaimable file pages (active_file and reclaimable slab are left out).
    memory.high is not used: it throttles and reclaims but does not kill (§17.3).
    Only this cgroup's own limit is read; a tighter ancestor limit is not walked.
    Without a limit (or memory.current) the host value is returned.
    """
    # P0-CONFIRM: "reclaimable file pages" = inactive_file only (conservative). Compare
    # with file / file + slab_reclaimable against real reclaim in the 24 h VM record.
    host = host_meminfo.get("MemAvailable")
    if cgroup.memory_max is None or cgroup.memory_current is None:
        return host
    inside = cgroup.memory_max - cgroup.memory_current + (cgroup.inactive_file or 0)
    inside = max(0, min(inside, cgroup.memory_max))
    return inside if host is None else min(host, inside)


def _under(root: Path, spec: str | Path) -> Path:
    """A host path re-rooted under ``root`` (relative paths are taken from ``root``)."""
    p = Path(spec)
    return root / p.relative_to("/") if p.is_absolute() else root / p


def _cgroup_path(root: Path, spec: str | Path) -> Path:
    """Relative specs are under <root>/sys/fs/cgroup; absolute ones are host paths
    re-rooted under ``root``."""
    p = Path(spec)
    return _under(root, p) if p.is_absolute() else root / CGROUP_MOUNT / p


def _cgroup_name(root: Path, path: Path) -> str:
    try:
        return path.relative_to(root / CGROUP_MOUNT).as_posix()
    except ValueError:
        pass
    try:
        return "/" + path.relative_to(root).as_posix()
    except ValueError:
        return str(path)


def _resolve_cgroups(
    root: Path, spec: Iterable[str | Path] | Mapping[str, str | Path] | str | Path
) -> list[tuple[str, Path]]:
    """(name, dir) pairs. A mapping gives explicit names; otherwise the name is the
    path under the cgroup mount. Entries with * ? [ are globs (transient worker
    services, e.g. ``system.slice/orch-*.service``), expanded in sorted order."""
    if isinstance(spec, Mapping):
        return [(str(name), _cgroup_path(root, p)) for name, p in spec.items()]
    if isinstance(spec, str | Path):
        spec = [spec]
    out: list[tuple[str, Path]] = []
    for item in spec:
        text = str(item)
        if _GLOB_CHARS.isdisjoint(text):
            path = _cgroup_path(root, text)
            out.append((_cgroup_name(root, path), path))
            continue
        base, pattern = (root, text.lstrip("/")) if text.startswith("/") else (root / CGROUP_MOUNT, text)
        if not pattern:
            continue
        for path in sorted(base.glob(pattern)):
            if path.is_dir():
                out.append((_cgroup_name(root, path), path))
    return out


# --------------------------------------------------------------------------- sample


@dataclass(frozen=True, kw_only=True)
class LinuxSample:
    """One Linux measurement (§17.2). None = not available on this host."""

    ts: float
    mem_total: int | None = None
    mem_available: int | None = None  # host /proc/meminfo
    #: min(host, container cgroup) when a container cgroup is given, else = mem_available
    mem_available_effective: int | None = None
    swap_total: int | None = None
    swap_free: int | None = None
    psi_memory: Psi | None = None
    psi_cpu: Psi | None = None
    psi_io: Psi | None = None
    oom_kill: int | None = None  # cumulative, /proc/vmstat
    pswpin: int | None = None  # cumulative pages swapped in
    pswpout: int | None = None  # cumulative pages swapped out
    cpu: CpuTimes | None = None
    ncpu: int | None = None
    load1: float | None = None
    tasks: int | None = None
    disk_free: int | None = None  # bytes available to unprivileged users
    cgroups: dict[str, CgroupSample] = field(default_factory=dict)

    # The two methods below let measure/record.py record a LinuxSample directly.

    def as_dict(self) -> dict[str, Any]:
        """The flat record (see as_record)."""
        return as_record(self)

    def derived(self, prev: LinuxSample | None) -> dict[str, Any]:
        """Fields that need the previous sample: CPU steal share and stop reasons."""
        steal = None
        if prev is not None and prev.cpu is not None and self.cpu is not None:
            steal = steal_fraction(prev.cpu, self.cpu)
        return {"cpu_steal_fraction": steal, "stop_signals": early_stop_signals(prev, self)}


def _read_psi(path: Path) -> Psi | None:
    text = _read(path)
    if text is None:
        return None
    return parse_psi(text) or None


def _disk_free(path: Path, statvfs: Callable[[str], Any]) -> int | None:
    try:
        st = statvfs(str(path))
    except OSError:
        return None
    return int(st.f_bavail) * int(st.f_frsize)


def sample_linux(
    root: Path | str = Path("/"),
    cgroup_dirs: Iterable[str | Path] | Mapping[str, str | Path] = (),
    now: Callable[[], float] = time.time,
    *,
    container_cgroup: str | Path | None = None,
    disk_path: str | Path | None = None,
    statvfs: Callable[[str], Any] = os.statvfs,
) -> LinuxSample:
    """Read one sample under ``root``. Never raises for missing or unreadable files.

    ``cgroup_dirs``: worker cgroups, relative to /sys/fs/cgroup (globs allowed) or a
    {name: dir} mapping; directories that do not exist are left out.
    ``container_cgroup``: the cgroup whose limit bounds this host's view (e.g. "."
    inside a container); feeds ``mem_available_effective``.
    ``disk_path``: filesystem to report free space for (default: ``root``)."""
    root = Path(root)
    ts = now()
    proc = root / "proc"
    meminfo = parse_meminfo(_read(proc / "meminfo") or "")
    vmstat = parse_vmstat(_read(proc / "vmstat") or "")
    stat_text = _read(proc / "stat") or ""
    load = parse_loadavg(_read(proc / "loadavg") or "")

    cgroups: dict[str, CgroupSample] = {}
    for name, path in _resolve_cgroups(root, cgroup_dirs):
        cg = read_cgroup(path)
        if cg is not None:
            cgroups[name] = cg

    mem_available = meminfo.get("MemAvailable")
    effective = mem_available
    if container_cgroup is not None:
        own = read_cgroup(_cgroup_path(root, container_cgroup))
        if own is not None:
            effective = container_mem_available(own, meminfo)

    disk = root if disk_path is None else _under(root, disk_path)
    load1 = load.get("load1")
    tasks = load.get("tasks")
    return LinuxSample(
        ts=ts,
        mem_total=meminfo.get("MemTotal"),
        mem_available=mem_available,
        mem_available_effective=effective,
        swap_total=meminfo.get("SwapTotal"),
        swap_free=meminfo.get("SwapFree"),
        psi_memory=_read_psi(proc / "pressure" / "memory"),
        psi_cpu=_read_psi(proc / "pressure" / "cpu"),
        psi_io=_read_psi(proc / "pressure" / "io"),
        oom_kill=vmstat.get("oom_kill"),
        pswpin=vmstat.get("pswpin"),
        pswpout=vmstat.get("pswpout"),
        cpu=parse_proc_stat_cpu(stat_text),
        ncpu=parse_proc_stat_ncpu(stat_text),
        load1=load1,
        tasks=None if tasks is None else int(tasks),
        disk_free=_disk_free(disk, statvfs),
        cgroups=cgroups,
    )


_SCALAR_FIELDS = (
    "ts",
    "mem_total",
    "mem_available",
    "mem_available_effective",
    "swap_total",
    "swap_free",
    "oom_kill",
    "pswpin",
    "pswpout",
    "ncpu",
    "load1",
    "tasks",
    "disk_free",
)


def as_record(sample: LinuxSample) -> dict[str, Any]:
    """Flat JSON-able dict for the shared recorder (measure/record.py).

    Keys: the scalar fields as named; ``psi_<memory|cpu|io>_<some|full>_<avg10|avg60|
    avg300|total>`` (always present, None when missing); ``cpu_<field>`` jiffies; and
    per cgroup ``cg[<name>].<field>`` plus ``cg[<name>].events_<event>``."""
    rec: dict[str, Any] = {"kind": "linux"}
    for name in _SCALAR_FIELDS:
        rec[name] = getattr(sample, name)
    for res, psi in (("memory", sample.psi_memory), ("cpu", sample.psi_cpu), ("io", sample.psi_io)):
        for line in ("some", "full"):
            values = (psi or {}).get(line, {})
            for key in _PSI_KEYS:
                rec[f"psi_{res}_{line}_{key}"] = values.get(key)
    for name in _CPU_FIELDS:
        rec[f"cpu_{name}"] = None if sample.cpu is None else getattr(sample.cpu, name)
    for cg_name, cg in sorted(sample.cgroups.items()):
        prefix = f"cg[{cg_name}]."
        rec[prefix + "memory_current"] = cg.memory_current
        rec[prefix + "memory_peak"] = cg.memory_peak
        rec[prefix + "memory_high"] = cg.memory_high
        rec[prefix + "memory_max"] = cg.memory_max
        rec[prefix + "anon"] = cg.anon
        rec[prefix + "file"] = cg.file
        rec[prefix + "inactive_file"] = cg.inactive_file
        rec[prefix + "pids_current"] = cg.pids_current
        for event, count in sorted(cg.events.items()):
            rec[f"{prefix}events_{event}"] = count
    return rec


# --------------------------------------------------------------------------- signals


def _increase(before: int | None, after: int | None) -> int:
    """Counter increase; a counter that went down was reset, so ``after`` is all new."""
    if before is None or after is None:
        return 0
    return after if after < before else after - before


def _avg10(psi: Psi | None, line: str) -> float | None:
    return (psi or {}).get(line, {}).get("avg10")


def signal_code(reason: str) -> str:
    """The stable code of an early_stop_signals() reason."""
    return reason.partition(":")[0]


def early_stop_signals(prev: LinuxSample | None, cur: LinuxSample) -> list[str]:
    """Reasons to stop admission or start shedding on this host, as
    ``"<code>: <detail>"`` (codes: the SIG_* constants).

    Counter rules need ``prev`` (none on the first sample):
    - cgroup memory.events ``high`` rose: early stop on swapless VMs, where PSI may
      rise only just before OOM (§17.3). ``max`` and ``oom_kill`` rises are reported
      too (§17.2); a cgroup first seen in ``cur`` counts its whole counter.
    - host ``oom_kill`` rose (§17.5 stage 3). It also counts OOM kills inside a cgroup,
      so a cgroup_oom_kill comes with an oom_kill; telling resource_leak from
      resource_pressure is the caller's job (§17.3).
    Threshold rules on ``cur`` (PSI avg10): memory full >= 5 (§17.5 stage 3; the
    caller checks it holds 30 s), memory some >= 5 or full >= 0.5, cpu some >= 20
    (§17.3 admission). CPU steal is recorded but not a signal (threshold set in P1c).
    """
    # P0-CONFIRM: that memory.events high rises before PSI on a swapless VM (§17.3
    # "P0에서 확인"); compare both in the 24 h remote record.
    reasons: list[str] = []
    if prev is not None:
        for name, cg in sorted(cur.cgroups.items()):
            before = prev.cgroups.get(name)
            for event, code in (
                ("high", SIG_CGROUP_HIGH),
                ("max", SIG_CGROUP_MAX),
                ("oom_kill", SIG_CGROUP_OOM_KILL),
            ):
                start = before.events.get(event) if before is not None else 0
                n = _increase(start, cg.events.get(event))
                if n > 0:
                    reasons.append(f"{code}: {name} memory.events {event} +{n}")
        n = _increase(prev.oom_kill, cur.oom_kill)
        if n > 0:
            reasons.append(f"{SIG_OOM_KILL}: host oom_kill +{n}")

    mem_some = _avg10(cur.psi_memory, "some")
    mem_full = _avg10(cur.psi_memory, "full")
    cpu_some = _avg10(cur.psi_cpu, "some")
    for code, label, value, limit in (
        (SIG_PSI_MEMORY_FULL_SHED, "memory full", mem_full, PSI_MEMORY_FULL_SHED),
        (SIG_PSI_MEMORY_SOME, "memory some", mem_some, PSI_MEMORY_SOME_ADMIT),
        (SIG_PSI_MEMORY_FULL, "memory full", mem_full, PSI_MEMORY_FULL_ADMIT),
        (SIG_PSI_CPU_SOME, "cpu some", cpu_some, PSI_CPU_SOME_ADMIT),
    ):
        if value is not None and value >= limit:
            reasons.append(f"{code}: {label} avg10={value:.2f} >= {limit}")
    return reasons


# --------------------------------------------------------------------------- CLI


def main(argv: list[str] | None = None) -> int:
    """Print one sample as a JSON line (for a quick check on a VM)."""
    parser = argparse.ArgumentParser(description="Print one Linux measurement record (DESIGN §17.2).")
    parser.add_argument("--root", default="/", help="filesystem root to read (default /)")
    parser.add_argument(
        "--cgroup", action="append", default=[], help="worker cgroup dir or glob under /sys/fs/cgroup"
    )
    parser.add_argument("--container-cgroup", help='cgroup bounding this view, e.g. "." in a container')
    args = parser.parse_args(argv)
    sample = sample_linux(Path(args.root), args.cgroup, container_cgroup=args.container_cgroup)
    sys.stdout.write(json.dumps(as_record(sample), sort_keys=True) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
