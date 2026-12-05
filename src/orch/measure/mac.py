"""macOS host measurement (DESIGN §17.2, §17.3, §17.4).

One sample reads ``vm_stat``, ``sysctl`` and (optionally) ``ps``, each with a
timeout (§2.1), plus libproc for per-process ``phys_footprint``. RSS is never
used on macOS because it is far below the real footprint (§17.2).

Docker or any other Mac-hosted VM is found by process name or path only. The
``docker`` CLI is never called because it wakes the VM (§17.4).
"""

from __future__ import annotations

import ctypes
import dataclasses
import os
import re
import shutil
import subprocess
import sys
import time
from collections import defaultdict
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from functools import cache
from typing import Any

VM_STAT = "/usr/bin/vm_stat"
SYSCTL = "/usr/sbin/sysctl"
PS = "/bin/ps"
#: Every measurement command gets a time limit (§2.1).
CMD_TIMEOUT_S = 5.0
_CMD_ENV = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL": "C"}

SYSCTL_KEYS = (
    "hw.memsize",
    "hw.pagesize",
    "hw.ncpu",
    "kern.memorystatus_vm_pressure_level",
    "vm.swapusage",
    "kern.maxprocperuid",
    "vm.compressor.segment.total",
    "vm.compressor.segment.limit",
    "vm.loadavg",
)
PS_ARGS = ("-A", "-o", "pid=,ppid=,uid=,comm=")

#: ``kern.memorystatus_vm_pressure_level`` values (§1 item 14, §17.2).
PRESSURE_NAMES = {1: "normal", 2: "warn", 4: "critical"}

#: APFS data volume; "/" is the read-only system volume on current macOS (§17.2).
DATA_VOLUME = "/System/Volumes/Data"

#: Share of (total - wired) the compressor may hold before it stops helping (§17.2 v4).
#: P0-CONFIRM: calibrate this coefficient from the 24 h record on the target Mac.
COMPRESSOR_FRACTION = 0.5

#: vm_stat counters every sample needs (normalized names, see ``_norm_key``).
REQUIRED_VM_KEYS = (
    "free",
    "active",
    "inactive",
    "speculative",
    "wired_down",
    "purgeable",
    "file_backed",
    "anonymous",
    "stored_in_compressor",
    "occupied_by_compressor",
    "swapins",
    "swapouts",
)

Runner = Callable[..., Any]


class MeasureError(RuntimeError):
    """A measurement command failed or printed something we cannot parse."""


# --------------------------------------------------------------------- parsing


@dataclass(frozen=True)
class VmStat:
    page_size: int
    counters: dict[str, int]

    def pages_to_bytes(self, key: str) -> int:
        return self.counters[key] * self.page_size


_PAGE_SIZE_RE = re.compile(r"page size of (\d+) bytes")
_VM_LINE_RE = re.compile(r'^\s*"?([^":]+?)"?\s*:\s*(\d+)\.?\s*$')


def _norm_key(name: str) -> str:
    """'Pages wired down' -> 'wired_down', 'File-backed pages' -> 'file_backed'."""
    k = name.strip().strip('"').lower()
    k = k.removeprefix("pages ").removesuffix(" pages")
    return re.sub(r"[^a-z0-9]+", "_", k).strip("_")


def parse_vm_stat(text: str) -> VmStat:
    m = _PAGE_SIZE_RE.search(text)
    if not m:
        raise MeasureError("vm_stat: page size header not found")
    counters: dict[str, int] = {}
    for line in text.splitlines():
        lm = _VM_LINE_RE.match(line)
        if lm:
            counters[_norm_key(lm[1])] = int(lm[2])
    return VmStat(page_size=int(m[1]), counters=counters)


def parse_sysctl(text: str) -> dict[str, str]:
    """Parse ``name: value`` lines. Error lines from unknown oids are skipped."""
    out: dict[str, str] = {}
    for line in text.splitlines():
        if line.startswith("sysctl:") or ": " not in line:
            continue
        name, value = line.split(": ", 1)
        out[name.strip()] = value.strip()
    return out


_UNITS = {"": 1, "B": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}


def _size(text: str, label: str) -> int:
    m = re.search(rf"{label}\s*=\s*([\d.]+)\s*([KMGTB]?)", text)
    if not m:
        raise MeasureError(f"vm.swapusage: {label} not found")
    return int(float(m[1]) * _UNITS[m[2]])


def parse_swapusage(text: str) -> tuple[int, int]:
    """'total = 8192.00M  used = 6144.00M  free = ...' -> (total_bytes, used_bytes)."""
    return _size(text, "total"), _size(text, "used")


def parse_loadavg(text: str) -> tuple[float, float, float]:
    """'{ 5.72 5.49 4.91 }' -> (5.72, 5.49, 4.91)."""
    nums = re.findall(r"\d+(?:\.\d+)?", text)
    if len(nums) < 3:
        raise MeasureError(f"vm.loadavg: cannot parse {text!r}")
    return float(nums[0]), float(nums[1]), float(nums[2])


@dataclass(frozen=True)
class PsRow:
    pid: int
    ppid: int
    uid: int | None
    comm: str


def parse_ps(text: str) -> list[PsRow]:
    """Rows of ``ps -A -o pid=,ppid=,uid=,comm=``. ``comm`` may contain spaces."""
    rows: list[PsRow] = []
    for line in text.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 3 or not (parts[0].isdigit() and parts[1].isdigit()):
            continue
        uid = int(parts[2]) if parts[2].isdigit() else None
        rows.append(PsRow(int(parts[0]), int(parts[1]), uid, parts[3] if len(parts) > 3 else ""))
    return rows


def parse_pid_ppid(text: str) -> list[tuple[int, int]]:
    """Rows of ``ps -A -o pid=,ppid=``."""
    out: list[tuple[int, int]] = []
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            out.append((int(parts[0]), int(parts[1])))
    return out


# ------------------------------------------------------------- docker / VMs


@dataclass(frozen=True)
class VmProcess:
    pid: int
    kind: str
    comm: str


#: Executable basename (lowercase) -> VM kind. Only processes that hold guest
#: memory, or that run only while a VM is up. Docker's backend, UI, vmnetd and
#: build helpers are not listed: they run while the VM sleeps (Resource Saver).
#: P0-CONFIRM: names of the VM-holding processes of Docker Desktop (VZ and
#: Docker VMM), OrbStack and colima, recorded with each VM actually running.
_VM_NAMES = {
    "com.docker.virtualization": "docker-vz",
    "com.docker.krun": "docker-krun",
    "com.docker.hyperkit": "hyperkit",
    "hyperkit": "hyperkit",
    "krunkit": "krunkit",
    "vfkit": "vfkit",
    # Guest memory of any Virtualization.framework VM lives in this XPC service.
    "com.apple.virtualization.virtualmachine": "vz",
    "orbstack helper": "orbstack",
    "limactl": "lima",
    "colima": "lima",
    "prl_vm_app": "parallels",
    "vmware-vmx": "vmware",
}
_VM_PREFIXES = (("qemu-system-", "qemu"),)


def _vm_kind(comm: str) -> str | None:
    base = comm.rstrip("/").rsplit("/", 1)[-1].strip().lower()
    if base in _VM_NAMES:
        return _VM_NAMES[base]
    for prefix, kind in _VM_PREFIXES:
        if base.startswith(prefix):
            return kind
    return None


def docker_vm_processes(ps_rows: Iterable[PsRow]) -> list[VmProcess]:
    """VM processes found by name/path only. Never runs ``docker`` (§17.4)."""
    out: list[VmProcess] = []
    for row in ps_rows:
        kind = _vm_kind(row.comm)
        if kind:
            out.append(VmProcess(row.pid, kind, row.comm))
    return out


# ------------------------------------------------------ libproc footprint


class RusageInfoV2(ctypes.Structure):
    """``struct rusage_info_v2`` from <sys/resource.h>."""

    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        ("ri_user_time", ctypes.c_uint64),
        ("ri_system_time", ctypes.c_uint64),
        ("ri_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_interrupt_wkups", ctypes.c_uint64),
        ("ri_pageins", ctypes.c_uint64),
        ("ri_wired_size", ctypes.c_uint64),
        ("ri_resident_size", ctypes.c_uint64),
        ("ri_phys_footprint", ctypes.c_uint64),
        ("ri_proc_start_abstime", ctypes.c_uint64),
        ("ri_proc_exit_abstime", ctypes.c_uint64),
        ("ri_child_user_time", ctypes.c_uint64),
        ("ri_child_system_time", ctypes.c_uint64),
        ("ri_child_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_child_interrupt_wkups", ctypes.c_uint64),
        ("ri_child_pageins", ctypes.c_uint64),
        ("ri_child_elapsed_abstime", ctypes.c_uint64),
        ("ri_diskio_bytesread", ctypes.c_uint64),
        ("ri_diskio_byteswritten", ctypes.c_uint64),
    ]


RUSAGE_INFO_V2 = 2


@cache
def _proc_pid_rusage() -> Any:
    if sys.platform != "darwin":
        return None
    fn = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True).proc_pid_rusage
    fn.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.POINTER(RusageInfoV2)]
    fn.restype = ctypes.c_int
    return fn


def rusage_v2(pid: int) -> RusageInfoV2 | None:
    """``proc_pid_rusage(pid, RUSAGE_INFO_V2)``. None when gone, not ours, or not macOS."""
    fn = _proc_pid_rusage()
    if fn is None or pid <= 0:
        return None
    info = RusageInfoV2()
    if fn(int(pid), RUSAGE_INFO_V2, ctypes.byref(info)) != 0:
        return None
    return info


def phys_footprint(pid: int) -> int | None:
    """Real footprint in bytes (``ri_phys_footprint``), the macOS worker size (§17.2)."""
    info = rusage_v2(pid)
    return None if info is None else int(info.ri_phys_footprint)


@dataclass(frozen=True)
class TreeFootprint:
    root_pid: int
    total_bytes: int
    pids: tuple[int, ...]
    #: Pids whose footprint could not be read (exited, or another user's).
    unmeasured: tuple[int, ...]


def tree_footprint(
    root_pid: int,
    *,
    run: Runner = subprocess.run,
    footprint: Callable[[int], int | None] = phys_footprint,
) -> TreeFootprint:
    """Sum ``phys_footprint`` over ``root_pid`` and its descendants (one ``ps`` call).

    MCP helpers are children of the CLI, so they are included (§1 item 4).
    XPC services are children of launchd and are not.
    """
    children: dict[int, list[int]] = defaultdict(list)
    for pid, ppid in parse_pid_ppid(_run([PS, "-A", "-o", "pid=,ppid="], run)):
        if pid != ppid:
            children[ppid].append(pid)
    order: list[int] = []
    seen: set[int] = set()
    stack = [root_pid]
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        order.append(pid)
        stack.extend(children.get(pid, ()))
    total = 0
    unmeasured: list[int] = []
    for pid in order:
        fp = footprint(pid)
        if fp is None:
            unmeasured.append(pid)
        else:
            total += fp
    return TreeFootprint(root_pid, total, tuple(order), tuple(unmeasured))


# ------------------------------------------------------------------ sample


@dataclass(frozen=True, kw_only=True)
class MacSample:
    """One §17.2 Mac sample. Memory values are bytes; swapins/outs are cumulative pages."""

    ts: float
    page_size: int
    total: int
    wired: int
    active: int
    inactive: int
    free: int
    speculative: int
    purgeable: int
    file_backed: int
    #: Uncompressed anonymous memory (§14 P0: large anonymous users break H).
    anonymous: int
    #: Physical memory the compressor holds. Not the logical stored amount (§17.2).
    compressor_occupied: int
    compressor_stored: int
    pressure_level: int | None
    pressure_name: str
    swapins: int
    swapouts: int
    swap_total: int | None
    swap_used: int | None
    compressor_segments: int | None
    compressor_segment_limit: int | None
    disk_free: int | None
    disk_path: str | None
    load1: float | None
    ncpu: int | None
    user_procs: int | None
    maxprocperuid: int | None
    #: Any Mac-hosted VM process seen (§17.4). None when ps was not available.
    docker_vm_running: bool | None
    docker_vm_kinds: tuple[str, ...] = ()
    docker_vm_footprint: int | None = None

    @property
    def compressor_segment_ratio(self) -> float | None:
        """Compressor segments in use / limit (§17.3 floor: 0.7 stop, 0.85 shed)."""
        if self.compressor_segments is None or not self.compressor_segment_limit:
            return None
        return self.compressor_segments / self.compressor_segment_limit

    def as_dict(self) -> dict[str, Any]:
        d = dataclasses.asdict(self)
        d["docker_vm_kinds"] = list(self.docker_vm_kinds)
        return d

    def derived(self, prev: Any) -> dict[str, Any]:
        """Recorder hook: H and rates for this sample (see ``orch.measure.record``)."""
        return derive(prev if isinstance(prev, MacSample) else None, self)


@dataclass(frozen=True)
class Headroom:
    h: int
    compressor_headroom: int
    reclaimable_headroom: int


def headroom(s: MacSample) -> Headroom:
    """H = min(compressor_headroom, reclaimable_headroom) (§17.2 v4).

    reclaimable uses min(inactive, file_backed) because vm_stat has no
    inactive-file counter; it may overestimate (P0-CONFIRM with the 24 h record).
    """
    comp = int(COMPRESSOR_FRACTION * (s.total - s.wired)) - s.compressor_occupied
    recl = s.free + s.speculative + s.purgeable + min(s.inactive, s.file_backed)
    return Headroom(min(comp, recl), comp, recl)


@dataclass(frozen=True)
class Rates:
    dt_s: float
    swapin_bps: float | None  # None when the counter went back (reboot)
    swapout_bps: float | None
    swap_used_growth_per_min: float | None  # bytes per minute, may be negative


def rates(prev: MacSample, cur: MacSample) -> Rates | None:
    """Swap-in/out bytes per second and swap_used growth per minute (§17.2, §17.3)."""
    dt = cur.ts - prev.ts
    if dt <= 0:
        return None

    def per_s(a: int, b: int) -> float | None:
        return None if b < a else (b - a) * cur.page_size / dt

    growth = None
    if prev.swap_used is not None and cur.swap_used is not None:
        growth = (cur.swap_used - prev.swap_used) / dt * 60.0
    return Rates(dt, per_s(prev.swapins, cur.swapins), per_s(prev.swapouts, cur.swapouts), growth)


def derive(prev: MacSample | None, cur: MacSample) -> dict[str, Any]:
    hr = headroom(cur)
    r = rates(prev, cur) if prev is not None else None
    return {
        "h": hr.h,
        "compressor_headroom": hr.compressor_headroom,
        "reclaimable_headroom": hr.reclaimable_headroom,
        "compressor_segment_ratio": cur.compressor_segment_ratio,
        "swapin_bps": r.swapin_bps if r else None,
        "swapout_bps": r.swapout_bps if r else None,
        "swap_used_growth_per_min": r.swap_used_growth_per_min if r else None,
        "rate_dt_s": r.dt_s if r else None,
    }


def _run(argv: Sequence[str], run: Runner, *, allow_nonzero: bool = False) -> str:
    name = os.path.basename(argv[0])
    try:
        cp = run(list(argv), capture_output=True, text=True, timeout=CMD_TIMEOUT_S, check=False, env=_CMD_ENV)
    except subprocess.TimeoutExpired as e:
        raise MeasureError(f"{name} timed out after {CMD_TIMEOUT_S:g}s") from e
    except OSError as e:
        raise MeasureError(f"{name}: {e}") from e
    out = cp.stdout or ""
    if cp.returncode != 0 and not (allow_nonzero and out.strip()):
        err = (cp.stderr or "").strip()[:200]
        raise MeasureError(f"{name} exited {cp.returncode}: {err}")
    return out


def _int(d: dict[str, str], key: str) -> int | None:
    v = d.get(key)
    return int(v) if v is not None and v.strip().isdigit() else None


def _disk_free(disk_usage: Callable[[str], Any], paths: Sequence[str]) -> tuple[int | None, str | None]:
    for p in paths:
        try:
            return int(disk_usage(p).free), p
        except OSError:
            continue
    return None, None


def sample_mac(
    run: Runner = subprocess.run,
    now: Callable[[], float] = time.time,
    *,
    ps_rows: Sequence[PsRow] | None = None,
    with_ps: bool = True,
    disk_usage: Callable[[str], Any] = shutil.disk_usage,
    footprint: Callable[[int], int | None] = phys_footprint,
    uid: int | None = None,
    disk_paths: Sequence[str] = (DATA_VOLUME, "/"),
) -> MacSample:
    """Take one Mac sample with at most three subprocess calls (§17.2).

    Pass ``ps_rows`` to reuse a recent ``ps`` view, or ``with_ps=False`` to skip
    process counts and VM detection. ``ps`` failing is not fatal; vm_stat and
    sysctl failing is.
    """
    ts = now()
    vm = parse_vm_stat(_run([VM_STAT], run))
    missing = [k for k in REQUIRED_VM_KEYS if k not in vm.counters]
    if missing:
        raise MeasureError(f"vm_stat: missing {', '.join(missing)}")
    # sysctl exits 1 when one oid is unknown but still prints the others.
    sc = parse_sysctl(_run([SYSCTL, *SYSCTL_KEYS], run, allow_nonzero=True))
    total = _int(sc, "hw.memsize")
    if total is None:
        raise MeasureError("sysctl: hw.memsize missing")

    swap_total = swap_used = None
    if "vm.swapusage" in sc:
        swap_total, swap_used = parse_swapusage(sc["vm.swapusage"])
    load1 = parse_loadavg(sc["vm.loadavg"])[0] if "vm.loadavg" in sc else None
    level = _int(sc, "kern.memorystatus_vm_pressure_level")

    if ps_rows is None and with_ps:
        try:
            ps_rows = parse_ps(_run([PS, *PS_ARGS], run))
        except MeasureError:
            ps_rows = None
    user_procs = vm_running = vm_fp = None
    vm_kinds: tuple[str, ...] = ()
    if ps_rows is not None:
        me = os.getuid() if uid is None else uid
        user_procs = sum(1 for r in ps_rows if r.uid == me)
        vms = docker_vm_processes(ps_rows)
        vm_running = bool(vms)
        vm_kinds = tuple(sorted({v.kind for v in vms}))
        fps = [fp for fp in (footprint(v.pid) for v in vms) if fp is not None]
        vm_fp = sum(fps) if fps else None

    disk_free, disk_path = _disk_free(disk_usage, disk_paths)
    b = vm.pages_to_bytes
    return MacSample(
        ts=ts,
        page_size=vm.page_size,
        total=total,
        wired=b("wired_down"),
        active=b("active"),
        inactive=b("inactive"),
        free=b("free"),
        speculative=b("speculative"),
        purgeable=b("purgeable"),
        file_backed=b("file_backed"),
        anonymous=b("anonymous"),
        compressor_occupied=b("occupied_by_compressor"),
        compressor_stored=b("stored_in_compressor"),
        pressure_level=level,
        pressure_name=PRESSURE_NAMES.get(level, "unknown") if level is not None else "unknown",
        # P0-CONFIRM: vm_stat Swapins/Swapouts are taken as pages of the vm_stat page
        # size; check against vm.compressor.swapper byte counters on the real Mac.
        swapins=vm.counters["swapins"],
        swapouts=vm.counters["swapouts"],
        swap_total=swap_total,
        swap_used=swap_used,
        compressor_segments=_int(sc, "vm.compressor.segment.total"),
        compressor_segment_limit=_int(sc, "vm.compressor.segment.limit"),
        disk_free=disk_free,
        disk_path=disk_path,
        load1=load1,
        ncpu=_int(sc, "hw.ncpu"),
        user_procs=user_procs,
        maxprocperuid=_int(sc, "kern.maxprocperuid"),
        docker_vm_running=vm_running,
        docker_vm_kinds=vm_kinds,
        docker_vm_footprint=vm_fp,
    )


class MacSampler:
    """Callable sample source for ``record()``.

    ``ps -A`` costs about 40 ms on a busy Mac, so the process view is refreshed
    at most every ``ps_every_s``; vm_stat and sysctl run every call. VM
    footprints are re-read every call from the cached pids.
    """

    def __init__(
        self,
        *,
        ps_every_s: float = 30.0,
        run: Runner = subprocess.run,
        now: Callable[[], float] = time.time,
        clock: Callable[[], float] = time.monotonic,
        **sample_kwargs: Any,
    ) -> None:
        self.ps_every_s = ps_every_s
        self._run = run
        self._now = now
        self._clock = clock
        self._kw = sample_kwargs
        self._rows: list[PsRow] | None = None
        self._rows_at: float | None = None

    def __call__(self) -> MacSample:
        t = self._clock()
        if self._rows_at is None or t - self._rows_at >= self.ps_every_s:
            self._rows_at = t
            try:
                self._rows = parse_ps(_run([PS, *PS_ARGS], self._run))
            except MeasureError:
                self._rows = None
        return sample_mac(
            self._run, self._now, ps_rows=self._rows, with_ps=self._rows is not None, **self._kw
        )
