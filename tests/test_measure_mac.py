import ctypes
import json
import os
import resource
import subprocess
from pathlib import Path

import pytest

from orch.measure import mac
from orch.measure.mac import (
    MacSample,
    MacSampler,
    MeasureError,
    PsRow,
    docker_vm_processes,
    headroom,
    parse_loadavg,
    parse_ps,
    parse_swapusage,
    parse_sysctl,
    parse_vm_stat,
    rates,
    sample_mac,
    tree_footprint,
)

FIX = Path(__file__).parent / "fixtures" / "mac"
P = 16384  # page size in the *_warn fixtures (synthetic, recorded layout)
MiB = 1 << 20
GiB = 1 << 30


def fixture(name: str) -> str:
    return (FIX / name).read_text()


class FakeRun:
    """Stands in for subprocess.run. Maps the executable basename to (rc, stdout) or an exception."""

    def __init__(self, **outputs):
        self.outputs = outputs
        self.calls = []

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        out = self.outputs[os.path.basename(argv[0])]
        if isinstance(out, BaseException):
            raise out
        rc, stdout = out
        return subprocess.CompletedProcess(argv, rc, stdout, "err text" if rc else "")


def recorded_run(ps="ps_docker_idle.txt"):
    return FakeRun(
        vm_stat=(0, fixture("vm_stat_warn.txt")),
        sysctl=(0, fixture("sysctl_warn.txt")),
        ps=(0, fixture(ps)),
    )


class Disk:
    def __init__(self, free=100 * GiB, fail=()):
        self.free, self.fail, self.asked = free, set(fail), []

    def __call__(self, path):
        self.asked.append(path)
        if path in self.fail:
            raise OSError("no such volume")
        return type("Usage", (), {"free": self.free})()


def no_footprint(pid):
    raise AssertionError("footprint must not be read when no VM runs")


def make_sample(**kw) -> MacSample:
    base = dict(
        ts=1000.0,
        page_size=P,
        total=16 * GiB,
        wired=4 * GiB,
        active=3 * GiB,
        inactive=2 * GiB,
        free=256 * MiB,
        speculative=256 * MiB,
        purgeable=0,
        file_backed=1 * GiB,
        anonymous=3 * GiB,
        compressor_occupied=5 * GiB,
        compressor_stored=9 * GiB,
        pressure_level=2,
        pressure_name="warn",
        swapins=1000,
        swapouts=2000,
        swap_total=20 * GiB,
        swap_used=10 * GiB,
        compressor_segments=400,
        compressor_segment_limit=1000,
        disk_free=100 * GiB,
        disk_path="/System/Volumes/Data",
        load1=4.0,
        ncpu=10,
        user_procs=500,
        maxprocperuid=4000,
        docker_vm_running=False,
    )
    base.update(kw)
    return MacSample(**base)


# ------------------------------------------------------------------ parsing


def test_parse_vm_stat_recorded_layout():
    vm = parse_vm_stat(fixture("vm_stat_warn.txt"))
    assert vm.page_size == P
    c = vm.counters
    assert c["free"] == 8000
    assert c["inactive"] == 250000
    assert c["speculative"] == 20000
    assert c["wired_down"] == 500000
    assert c["purgeable"] == 100
    assert c["file_backed"] == 200000
    assert c["anonymous"] == 370000
    assert c["stored_in_compressor"] == 1500000
    assert c["occupied_by_compressor"] == 900000
    assert c["swapins"] == 500000000
    assert c["swapouts"] == 550000000
    assert c["translation_faults"] == 30000000000
    assert c["copy_on_write"] == 1500000000
    assert set(mac.REQUIRED_VM_KEYS) <= set(c)
    # The fixture is self-consistent with sysctl_warn.txt: resident + compressor pages fit in hw.memsize.
    memsize = int(parse_sysctl(fixture("sysctl_warn.txt"))["hw.memsize"])
    keys = ("free", "active", "inactive", "speculative", "wired_down", "occupied_by_compressor")
    used = sum(c[k] for k in keys)
    assert 0.9 * memsize < used * P <= memsize


def test_parse_vm_stat_intel_page_size():
    vm = parse_vm_stat(fixture("synthetic_vm_stat_intel.txt"))
    assert vm.page_size == 4096
    assert vm.pages_to_bytes("wired_down") == 300000 * 4096


def test_parse_vm_stat_without_header_fails():
    with pytest.raises(MeasureError):
        parse_vm_stat("Pages free: 1.\n")


def test_parse_sysctl_recorded_and_skips_errors():
    sc = parse_sysctl(fixture("sysctl_warn.txt") + "sysctl: unknown oid 'vm.nope'\n")
    assert sc["hw.memsize"] == str(32 * GiB)
    assert sc["kern.memorystatus_vm_pressure_level"] == "2"
    assert sc["vm.compressor.segment.total"] == "400000"
    assert sc["vm.compressor.segment.limit"] == "800000"
    assert sc["vm.loadavg"] == "{ 6.00 5.00 4.00 }"
    assert not any(k.startswith("sysctl") for k in sc)


def test_parse_swapusage():
    total, used = parse_swapusage("total = 8192.00M  used = 6144.00M  free = 2048.00M  (encrypted)")
    assert (total, used) == (8 * GiB, 6 * GiB)
    _, used = parse_swapusage("total = 100.00M  used = 12.34M  free = 87.66M")
    assert used == int(12.34 * MiB) == 12939427  # fractional MiB, truncated
    assert parse_swapusage("total = 2.00G  used = 512.00M  free = 1.50G") == (2 * GiB, 512 * MiB)
    with pytest.raises(MeasureError):
        parse_swapusage("garbage")


def test_parse_loadavg():
    assert parse_loadavg("{ 6.00 5.00 4.00 }") == (6.0, 5.0, 4.0)
    assert parse_loadavg("{ 1.25 0.50 0.75 }") == (1.25, 0.5, 0.75)
    with pytest.raises(MeasureError):
        parse_loadavg("{ }")


def test_parse_ps_keeps_spaces_in_comm():
    rows = parse_ps(fixture("ps_docker_idle.txt"))
    assert len(rows) == 21
    desktop = next(r for r in rows if r.pid == 3021)
    assert desktop == PsRow(3021, 3011, 501, desktop.comm)
    assert desktop.comm.endswith("/Docker Desktop")
    assert sum(1 for r in rows if r.uid == 501) == 15


# ---------------------------------------------------------- H and rates


def test_headroom_compressor_bound():
    # compressor: 0.5 * (16 - 4) GiB - 5 GiB = 1 GiB
    # reclaimable: 0.25 + 0.25 + 0 + min(2, 1) GiB = 1.5 GiB
    hr = headroom(make_sample())
    assert hr.compressor_headroom == 1 * GiB
    assert hr.reclaimable_headroom == 1536 * MiB
    assert hr.h == 1 * GiB


def test_headroom_reclaimable_bound_and_inactive_cap():
    # Big uncompressed anonymous use: little compressed, little reclaimable (§17.2 v4).
    s = make_sample(compressor_occupied=1 * GiB, inactive=512 * MiB, file_backed=3 * GiB, purgeable=64 * MiB)
    hr = headroom(s)
    assert hr.compressor_headroom == 5 * GiB  # 0.5 * 12 - 1
    assert hr.reclaimable_headroom == (256 + 256 + 64 + 512) * MiB  # min(inactive, file_backed) = inactive
    assert hr.h == hr.reclaimable_headroom


def test_headroom_recorded_fixture_is_negative():
    s = sample_mac(recorded_run(), lambda: 0.0, disk_usage=Disk(), footprint=no_footprint, uid=501)
    hr = headroom(s)
    # 0.5 * (memsize - wired) - compressor occupied, in pages: 0.5 * (2097152 - 500000) - 900000
    assert s.total == 2097152 * P
    assert hr.compressor_headroom == (798576 - 900000) * P == -1661730816
    # (free + speculative + purgeable + min(inactive, file_backed)) pages
    assert hr.reclaimable_headroom == (8000 + 20000 + 100 + 200000) * P == 3737190400
    assert hr.h == hr.compressor_headroom < 0


def test_rates():
    prev = make_sample(ts=100.0, swapins=1000, swapouts=2000, swap_used=10 * GiB)
    cur = make_sample(ts=102.0, swapins=1128, swapouts=2064, swap_used=10 * GiB + 4 * MiB)
    r = rates(prev, cur)
    assert r.dt_s == 2.0
    assert r.swapin_bps == 128 * P / 2 == 1 * MiB
    assert r.swapout_bps == 64 * P / 2
    assert r.swap_used_growth_per_min == 120 * MiB  # 4 MiB in 2 s


def test_rates_counter_reset_and_bad_dt():
    prev = make_sample(ts=100.0, swapins=1000)
    assert rates(prev, make_sample(ts=100.0)) is None
    r = rates(prev, make_sample(ts=105.0, swapins=10, swap_used=None))
    assert r.swapin_bps is None  # reboot reset the counter
    assert r.swap_used_growth_per_min is None


def test_derived_hook_and_dict_are_json():
    prev = make_sample(ts=100.0)
    cur = make_sample(ts=102.0, swapins=1128)
    d = cur.derived(prev)
    assert d["h"] == 1 * GiB
    assert d["swapin_bps"] == 1 * MiB
    assert d["compressor_segment_ratio"] == 0.4
    assert cur.derived(None)["swapin_bps"] is None
    json.dumps(cur.as_dict() | d, allow_nan=False)


def test_segment_ratio_missing_limit():
    assert make_sample(compressor_segment_limit=None).compressor_segment_ratio is None
    assert make_sample(compressor_segment_limit=0).compressor_segment_ratio is None


# ------------------------------------------------------------- docker / VMs


def test_docker_desktop_with_sleeping_vm_is_not_a_vm():
    assert docker_vm_processes(parse_ps(fixture("ps_docker_idle.txt"))) == []


def test_vm_processes_by_name():
    vms = docker_vm_processes(parse_ps(fixture("synthetic_ps_vms.txt")))
    by_pid = {v.pid: v.kind for v in vms}
    assert by_pid == {
        50001: "docker-vz",
        50002: "vz",
        50003: "docker-krun",
        50004: "krunkit",
        50005: "qemu",
        50006: "vfkit",
        50007: "hyperkit",
        50008: "orbstack",
        50009: "lima",
        50010: "lima",
    }
    # backend, UI, vmnetd, the docker CLI and qemu-img are not VMs
    assert not {1, 600, 3000, 3021, 50011, 50012} & set(by_pid)


# ------------------------------------------------------------------- sample


def test_sample_mac_recorded():
    run = recorded_run()
    disk = Disk(free=101 * GiB)
    s = sample_mac(run, lambda: 1234.5, disk_usage=disk, footprint=no_footprint, uid=501)
    assert s.ts == 1234.5
    assert s.page_size == P
    assert s.total == 32 * GiB
    assert s.wired == 500000 * P
    assert s.compressor_occupied == 900000 * P
    assert s.compressor_stored == 1500000 * P
    assert s.anonymous == 370000 * P
    assert s.file_backed == 200000 * P
    assert (s.pressure_level, s.pressure_name) == (2, "warn")
    assert (s.swapins, s.swapouts) == (500000000, 550000000)
    assert (s.swap_total, s.swap_used) == (8192 * MiB, 6144 * MiB)
    assert (s.compressor_segments, s.compressor_segment_limit) == (400000, 800000)
    assert s.compressor_segment_ratio == 400000 / 800000
    assert (s.load1, s.ncpu, s.maxprocperuid) == (6.0, 10, 4000)
    assert s.user_procs == 15
    assert s.docker_vm_running is False and s.docker_vm_kinds == () and s.docker_vm_footprint is None
    assert (s.disk_free, s.disk_path) == (101 * GiB, "/System/Volumes/Data")
    # Three commands, absolute paths, all with a timeout, never docker (§2.1, §17.4).
    assert [c[0][0] for c in run.calls] == [mac.VM_STAT, mac.SYSCTL, mac.PS]
    assert all(kw["timeout"] == mac.CMD_TIMEOUT_S for _, kw in run.calls)
    assert not any("docker" in arg for argv, _ in run.calls for arg in argv)


def test_sample_mac_vm_footprint():
    fps = {50001: 100 * MiB, 50002: 3 * GiB, 50005: None}
    s = sample_mac(
        recorded_run("synthetic_ps_vms.txt"), lambda: 0.0, disk_usage=Disk(), footprint=fps.get, uid=501
    )
    assert s.docker_vm_running is True
    assert set(s.docker_vm_kinds) >= {"docker-vz", "vz", "qemu", "orbstack"}
    assert s.docker_vm_footprint == 3 * GiB + 100 * MiB


def test_sample_mac_ps_failure_is_not_fatal():
    run = recorded_run()
    run.outputs["ps"] = (1, "")
    s = sample_mac(run, lambda: 0.0, disk_usage=Disk(), footprint=no_footprint)
    assert s.user_procs is None and s.docker_vm_running is None
    assert s.total == 32 * GiB


def test_sample_mac_vm_stat_timeout_raises():
    run = recorded_run()
    run.outputs["vm_stat"] = subprocess.TimeoutExpired(["vm_stat"], mac.CMD_TIMEOUT_S)
    with pytest.raises(MeasureError, match="timed out"):
        sample_mac(run, lambda: 0.0, disk_usage=Disk())


def test_sample_mac_sysctl_partial_output_ok_but_memsize_required():
    run = recorded_run()
    run.outputs["sysctl"] = (1, fixture("sysctl_warn.txt"))  # one unknown oid -> exit 1
    assert sample_mac(run, lambda: 0.0, disk_usage=Disk(), with_ps=False).total == 32 * GiB
    run.outputs["sysctl"] = (1, "kern.memorystatus_vm_pressure_level: 1\n")
    with pytest.raises(MeasureError, match="hw.memsize"):
        sample_mac(run, lambda: 0.0, disk_usage=Disk(), with_ps=False)


def test_sample_mac_missing_vm_counter_is_format_drift():
    run = recorded_run()
    run.outputs["vm_stat"] = (0, fixture("vm_stat_warn.txt").replace("Anonymous pages", "Anon pages"))
    with pytest.raises(MeasureError, match="anonymous"):
        sample_mac(run, lambda: 0.0, disk_usage=Disk(), with_ps=False)


def test_sample_mac_disk_falls_back_to_root():
    disk = Disk(fail={mac.DATA_VOLUME})
    s = sample_mac(recorded_run(), lambda: 0.0, disk_usage=disk, with_ps=False)
    assert disk.asked == [mac.DATA_VOLUME, "/"]
    assert s.disk_path == "/"
    assert s.user_procs is None


def test_mac_sampler_refreshes_ps_at_most_every_30s():
    run = recorded_run()
    t = [0.0]
    sampler = MacSampler(run=run, now=lambda: t[0], clock=lambda: t[0], disk_usage=Disk(), uid=501)
    for step in (0.0, 2.0, 2.0, 26.0):  # t = 0, 2, 4, 30
        t[0] += step
        assert sampler().user_procs == 15
    names = [os.path.basename(c[0][0]) for c in run.calls]
    assert names.count("ps") == 2
    assert names.count("vm_stat") == 4


def test_tree_footprint_sums_descendants():
    ps = "  1 0\n 10 1\n 11 10\n 12 10\n 13 11\n 20 1\n 21 20\n"
    run = FakeRun(ps=(0, ps))
    fps = {10: 500 * MiB, 11: 300 * MiB, 12: None, 13: 50 * MiB, 20: 9 * GiB}
    tf = tree_footprint(10, run=run, footprint=fps.get)
    assert set(tf.pids) == {10, 11, 12, 13}
    assert tf.total_bytes == 850 * MiB
    assert tf.unmeasured == (12,)
    assert run.calls[0][0] == [mac.PS, "-A", "-o", "pid=,ppid="]


def test_rusage_struct_layout():
    # uuid[16] + 18 uint64 fields (<sys/resource.h> rusage_info_v2)
    assert ctypes.sizeof(mac.RusageInfoV2) == 160
    assert mac.RusageInfoV2.ri_phys_footprint.offset == 16 + 7 * 8


# --------------------------------------------------------------------- live


@pytest.mark.macos
def test_live_phys_footprint_of_self():
    fp = mac.phys_footprint(os.getpid())
    assert fp is not None and 1 * MiB < fp < 64 * GiB
    info = mac.rusage_v2(os.getpid())
    # Layout check: resident size must agree with the kernel's peak RSS (bytes on macOS).
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    assert 0 < info.ri_resident_size <= peak * 1.05 + 4 * MiB
    assert mac.phys_footprint(999_999) is None
    tf = tree_footprint(os.getpid())
    assert tf.total_bytes >= fp * 0.9 and os.getpid() in tf.pids


@pytest.mark.macos
def test_live_sample_mac():
    s = mac.sample_mac()
    assert s.page_size in (4096, 16384)
    assert s.total > 1 * GiB and 0 < s.wired < s.total
    assert s.pressure_name in ("normal", "warn", "critical")
    assert s.swap_total is not None and s.compressor_segment_limit
    assert s.disk_free and s.ncpu and s.load1 is not None
    assert isinstance(s.docker_vm_running, bool)
    hr = headroom(s)
    assert hr.h == min(hr.compressor_headroom, hr.reclaimable_headroom)
