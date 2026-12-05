"""Linux measurement parsers and sampler (DESIGN §17.2, §17.3) on synthetic trees."""

import ast
import json
import sys
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace

import pytest

from orch.measure import linux
from orch.measure import record as record_mod
from orch.measure.linux import (
    CgroupSample,
    CpuTimes,
    LinuxSample,
    as_record,
    container_mem_available,
    early_stop_signals,
    parse_loadavg,
    parse_meminfo,
    parse_memory_events,
    parse_memory_stat,
    parse_proc_stat_cpu,
    parse_proc_stat_ncpu,
    parse_psi,
    parse_vmstat,
    read_cgroup,
    sample_linux,
    signal_code,
    steal_fraction,
)

FIX = Path(__file__).parent / "fixtures" / "linux"
K68 = FIX / "synthetic_k6_8"
K510 = FIX / "synthetic_k5_10"
CTR = FIX / "synthetic_container"
W1 = "system.slice/orch-w1.service"
W2 = "system.slice/orch-w2.service"
KIB = 1024
GIB = 1024**3


def fake_statvfs(bavail=1000, frsize=4096):
    return lambda _path: SimpleNamespace(f_bavail=bavail, f_frsize=frsize)


def codes(reasons):
    return [signal_code(r) for r in reasons]


# --------------------------------------------------------------------------- parsers


def test_parse_meminfo_converts_kb_and_keeps_counts():
    m = parse_meminfo((K68 / "proc/meminfo").read_text())
    assert m["MemTotal"] == 16364920 * KIB
    assert m["MemAvailable"] == 9876540 * KIB
    assert m["Active(file)"] == 2189240 * KIB
    assert m["SwapTotal"] == 0
    assert m["HugePages_Total"] == 0  # unitless count, not multiplied
    assert m["Hugepagesize"] == 2048 * KIB


def test_parse_meminfo_skips_garbage():
    assert parse_meminfo("junk\nMemFree: abc kB\nEmpty:\nMemTotal: 1 kB\nHugePages_Free: 3\n") == {
        "MemTotal": 1024,
        "HugePages_Free": 3,
    }


def test_parse_psi_some_and_full():
    psi = parse_psi((K68 / "proc/pressure/io").read_text())
    assert psi == {
        "some": {"avg10": 0.52, "avg60": 0.40, "avg300": 0.33, "total": 45678901},
        "full": {"avg10": 0.21, "avg60": 0.18, "avg300": 0.15, "total": 23456789},
    }
    assert isinstance(psi["some"]["total"], int)


def test_parse_psi_cpu_without_full_on_old_kernel():
    psi = parse_psi((K510 / "proc/pressure/cpu").read_text())
    assert set(psi) == {"some"}
    assert psi["some"]["avg10"] == 12.5


def test_parse_psi_bad_input():
    assert parse_psi("") == {}
    assert parse_psi("weird avg10=1\nsome avg10=x avg60=2.0 noeq\n") == {"some": {"avg60": 2.0}}


def test_parse_vmstat():
    v = parse_vmstat((K510 / "proc/vmstat").read_text())
    assert v["oom_kill"] == 3
    assert v["pswpin"] == 123456
    assert v["pswpout"] == 234567
    assert parse_vmstat("oom_kill x\nbad line here\npgfault 5\n") == {"pgfault": 5}


def test_parse_proc_stat_cpu_and_ncpu():
    text = (K68 / "proc/stat").read_text()
    cpu = parse_proc_stat_cpu(text)
    assert cpu == CpuTimes(
        user=1230000, nice=2300, system=455000, idle=95700000, iowait=12600, softirq=23000, steal=33500
    )
    assert cpu.total == 1230000 + 2300 + 455000 + 95700000 + 12600 + 23000 + 33500
    assert parse_proc_stat_ncpu(text) == 4
    assert parse_proc_stat_ncpu((K510 / "proc/stat").read_text()) == 2


def test_parse_proc_stat_cpu_short_line_and_missing():
    cpu = parse_proc_stat_cpu("cpu  10 0 5 100 1 0 2\n")  # pre-2.6.11 width: no steal/guest
    assert cpu is not None and cpu.steal == 0 and cpu.total == 118
    assert parse_proc_stat_cpu("intr 1 2\n") is None
    assert parse_proc_stat_cpu("cpu  a b c\n") is None
    assert parse_proc_stat_ncpu("") is None


def test_cpu_total_excludes_guest():
    assert CpuTimes(user=100, guest=40, nice=10, guest_nice=5, idle=50).total == 160


def test_steal_fraction():
    prev = CpuTimes(user=1000, idle=8000, steal=100)
    cur = CpuTimes(user=1500, idle=9300, steal=300)  # +500 +1300 +200 = 2000 elapsed
    assert steal_fraction(prev, cur) == pytest.approx(0.1)
    assert steal_fraction(cur, cur) is None  # no time passed
    assert steal_fraction(cur, prev) is None  # counters went back (reboot)


def test_parse_loadavg():
    assert parse_loadavg((K68 / "proc/loadavg").read_text()) == {
        "load1": 1.23,
        "load5": 0.98,
        "load15": 0.75,
        "running": 3,
        "tasks": 612,
    }
    assert parse_loadavg("") == {}
    assert parse_loadavg("x y z 1/2 3") == {}


def test_parse_memory_events_and_stat():
    events = parse_memory_events((K510 / "sys/fs/cgroup" / W1 / "memory.events").read_text())
    assert events == {"low": 0, "high": 248, "max": 0, "oom": 0, "oom_kill": 0}  # no oom_group_kill on 5.10
    stat = parse_memory_stat((K68 / "sys/fs/cgroup" / W1 / "memory.stat").read_text())
    assert stat["anon"] == 1300234240
    assert stat["file"] == stat["inactive_file"] + stat["active_file"]


# --------------------------------------------------------------------------- cgroups


def test_read_cgroup_with_peak_and_limits():
    cg = read_cgroup(K68 / "sys/fs/cgroup" / W1)
    assert cg == CgroupSample(
        memory_current=1879048192,
        memory_peak=2181038080,
        memory_high=2 * GIB,
        memory_max=3 * GIB,
        events={"low": 0, "high": 12, "max": 0, "oom": 0, "oom_kill": 0, "oom_group_kill": 0},
        anon=1300234240,
        file=536870912,
        inactive_file=402653184,
        pids_current=37,
    )


def test_read_cgroup_without_peak_old_kernel():
    cg = read_cgroup(K510 / "sys/fs/cgroup" / W1)
    assert cg is not None
    assert cg.memory_peak is None
    assert cg.memory_current == 1600126976
    assert cg.events["high"] == 248


def test_read_cgroup_unlimited_is_none():
    cg = read_cgroup(K68 / "sys/fs/cgroup" / W2)
    assert cg is not None
    assert cg.memory_high is None and cg.memory_max is None
    assert cg.memory_peak == GIB


def test_read_cgroup_missing_dir_and_empty_dir(tmp_path):
    assert read_cgroup(tmp_path / "gone.service") is None
    (tmp_path / "empty.service").mkdir()
    (tmp_path / "empty.service" / "memory.current").write_text("garbage\n")
    assert read_cgroup(tmp_path / "empty.service") == CgroupSample()


@pytest.mark.parametrize(
    ("cg", "host_avail", "expected"),
    [
        # limit 4 GiB, using 3.5 GiB, 256 MiB inactive cache: 0.5 GiB + 256 MiB inside
        (
            CgroupSample(memory_max=4 * GIB, memory_current=3584 * 2**20, inactive_file=256 * 2**20),
            40 * GIB,
            768 * 2**20,
        ),
        # host tighter than the cgroup
        (CgroupSample(memory_max=4 * GIB, memory_current=GIB, inactive_file=0), GIB // 2, GIB // 2),
        # no limit ("max") -> host value
        (CgroupSample(memory_max=None, memory_current=GIB), 5 * GIB, 5 * GIB),
        # over the limit (limit lowered at run time) -> clamped at 0
        (CgroupSample(memory_max=GIB, memory_current=2 * GIB, inactive_file=100), 5 * GIB, 0),
        # inactive_file larger than usage (bad data) -> clamped at the limit
        (CgroupSample(memory_max=GIB, memory_current=10, inactive_file=2 * GIB), 5 * GIB, GIB),
        # no inactive_file -> treated as 0
        (CgroupSample(memory_max=2 * GIB, memory_current=GIB), 5 * GIB, GIB),
        # memory.current missing -> host value
        (CgroupSample(memory_max=GIB), 5 * GIB, 5 * GIB),
    ],
)
def test_container_mem_available(cg, host_avail, expected):
    assert container_mem_available(cg, {"MemAvailable": host_avail}) == expected


def test_container_mem_available_without_host_value():
    cg = CgroupSample(memory_max=2 * GIB, memory_current=GIB)
    assert container_mem_available(cg, {}) == GIB
    assert container_mem_available(CgroupSample(), {}) is None


# --------------------------------------------------------------------------- sampler


def test_sample_linux_on_k6_8_tree():
    s = sample_linux(K68, [W1, W2], now=lambda: 1764900000.5, statvfs=fake_statvfs(250, 4096))
    assert s.ts == 1764900000.5
    assert s.mem_total == 16364920 * KIB
    assert s.mem_available == s.mem_available_effective == 9876540 * KIB
    assert s.swap_total == 0 and s.swap_free == 0
    assert s.psi_memory["full"]["avg60"] == 0.03
    assert s.psi_cpu["full"]["avg10"] == 0.0
    assert s.psi_io["some"]["total"] == 45678901
    assert s.oom_kill == 0 and s.pswpin == 0 and s.pswpout == 0
    assert s.cpu.steal == 33500
    assert s.ncpu == 4
    assert s.load1 == 1.23 and s.tasks == 612
    assert s.disk_free == 250 * 4096
    assert list(s.cgroups) == [W1, W2]
    assert s.cgroups[W1].memory_peak == 2181038080
    assert s.cgroups[W2].memory_max is None


def test_sample_linux_glob_mapping_and_missing_cgroups():
    specs = ["system.slice/orch-*.service", "system.slice/gone.service"]
    s = sample_linux(K68, specs, statvfs=fake_statvfs())
    assert list(s.cgroups) == [W1, W2]  # sorted glob; missing dir left out
    s = sample_linux(K68, {"w1": W1, "w9": "system.slice/orch-w9.service"}, statvfs=fake_statvfs())
    assert list(s.cgroups) == ["w1"]
    s = sample_linux(K68, "/sys/fs/cgroup/" + W2, statvfs=fake_statvfs())  # single absolute path
    assert list(s.cgroups) == [W2]


def test_sample_linux_old_kernel_tree():
    s = sample_linux(K510, ["system.slice/*.service"], statvfs=fake_statvfs())
    assert set(s.psi_cpu) == {"some"}
    assert s.swap_total == 2097148 * KIB and s.swap_free == 1234560 * KIB
    assert s.oom_kill == 3 and s.pswpin == 123456
    assert s.cgroups[W1].memory_peak is None
    rec = as_record(s)
    assert rec["psi_cpu_full_avg10"] is None
    assert rec["psi_cpu_some_avg10"] == 12.5
    assert rec[f"cg[{W1}].memory_peak"] is None
    assert f"cg[{W1}].events_oom_group_kill" not in rec


def test_sample_linux_container_view():
    s = sample_linux(CTR, container_cgroup=".", statvfs=fake_statvfs())
    assert s.mem_available == 41943040 * KIB  # host view from /proc/meminfo
    # 4 GiB - 3.5 GiB + 256 MiB inactive_file
    assert s.mem_available_effective == 4294967296 - 3758096384 + 268435456 == 768 * 2**20
    # PSI, stat, vmstat, loadavg left out of this tree
    assert s.psi_memory is None and s.psi_cpu is None and s.psi_io is None
    assert s.cpu is None and s.ncpu is None and s.load1 is None and s.tasks is None
    assert s.oom_kill is None
    assert s.cgroups == {}


def test_sample_linux_container_cgroup_missing_falls_back_to_host():
    s = sample_linux(CTR, container_cgroup="nope", statvfs=fake_statvfs())
    assert s.mem_available_effective == s.mem_available


def test_sample_linux_empty_root_never_raises(tmp_path):
    def broken_statvfs(_path):
        raise OSError("no fs")

    s = sample_linux(tmp_path, ["system.slice/*.service", W1], now=lambda: 1.0, statvfs=broken_statvfs)
    assert s == LinuxSample(ts=1.0)
    rec = as_record(s)
    assert rec["mem_available"] is None and rec["psi_memory_some_avg10"] is None


def test_sample_linux_psi_disabled_and_empty_files(tmp_path):
    (tmp_path / "proc" / "pressure").mkdir(parents=True)
    (tmp_path / "proc" / "pressure" / "memory").write_text("")  # psi=0 kernels: empty or EOPNOTSUPP
    (tmp_path / "proc" / "meminfo").write_text("MemAvailable: 10 kB\n")
    s = sample_linux(tmp_path, statvfs=fake_statvfs())
    assert s.psi_memory is None
    assert s.mem_available == 10 * KIB and s.mem_total is None


def test_sample_linux_default_disk_is_root():
    s = sample_linux(K68)
    assert isinstance(s.disk_free, int) and s.disk_free >= 0


def test_sample_linux_disk_path_is_rerooted():
    seen = []

    def statvfs(path):
        seen.append(path)
        return SimpleNamespace(f_bavail=1, f_frsize=1)

    sample_linux(K68, disk_path="/var/lib/orch", statvfs=statvfs)
    assert seen == [str(K68 / "var/lib/orch")]


def test_as_record_is_flat_and_json():
    s = sample_linux(K68, [W1, W2], now=lambda: 5.0, statvfs=fake_statvfs())
    rec = as_record(s)
    assert all(v is None or isinstance(v, str | int | float) for v in rec.values())
    assert json.loads(json.dumps(rec)) == rec
    assert rec["kind"] == "linux" and rec["ts"] == 5.0
    assert rec["mem_available"] == 9876540 * KIB
    assert rec["psi_memory_some_avg10"] == 0.0
    assert rec["psi_io_full_total"] == 23456789
    assert rec["cpu_steal"] == 33500
    assert rec[f"cg[{W1}].memory_current"] == 1879048192
    assert rec[f"cg[{W1}].inactive_file"] == 402653184
    assert rec[f"cg[{W1}].events_high"] == 12
    assert rec[f"cg[{W2}].memory_high"] is None
    psi_keys = [k for k in rec if k.startswith("psi_")]
    assert len(psi_keys) == 3 * 2 * 4  # always present, None when missing


# --------------------------------------------------------------------------- early stop


@pytest.fixture
def quiet():
    return sample_linux(K68, [W1, W2], now=lambda: 0.0, statvfs=fake_statvfs())


def with_events(sample, name, **events):
    cg = sample.cgroups[name]
    cgroups = dict(sample.cgroups)
    cgroups[name] = replace(cg, events={**cg.events, **events})
    return replace(sample, cgroups=cgroups)


def with_psi(sample, attr, line, avg10):
    psi = {k: dict(v) for k, v in (getattr(sample, attr) or {}).items()}
    psi.setdefault(line, {})["avg10"] = avg10
    return replace(sample, **{attr: psi})


def test_quiet_host_has_no_signals(quiet):
    assert early_stop_signals(None, quiet) == []
    assert early_stop_signals(quiet, quiet) == []


def test_cgroup_high_increase_is_early_stop(quiet):
    cur = with_events(quiet, W1, high=15)
    reasons = early_stop_signals(quiet, cur)
    assert reasons == [f"cgroup_high: {W1} memory.events high +3"]
    assert early_stop_signals(None, cur) == []  # no counter rules without prev


def test_cgroup_max_and_oom_kill_with_host_oom(quiet):
    cur = replace(with_events(quiet, W2, max=2, oom_kill=1), oom_kill=1)
    assert codes(early_stop_signals(quiet, cur)) == ["cgroup_max", "cgroup_oom_kill", "oom_kill"]


def test_new_cgroup_counts_whole_counter(quiet):
    prev = replace(quiet, cgroups={W1: quiet.cgroups[W1]})
    reasons = early_stop_signals(prev, with_events(quiet, W2, high=4))
    assert reasons == [f"cgroup_high: {W2} memory.events high +4"]


def test_counter_reset_counts_new_value(quiet):
    prev = with_events(quiet, W1, high=50)  # service restarted under the same name
    assert early_stop_signals(prev, with_events(quiet, W1, high=2)) == [
        f"cgroup_high: {W1} memory.events high +2"
    ]


def test_vanished_cgroup_and_missing_counters_are_quiet(quiet):
    assert early_stop_signals(quiet, replace(quiet, cgroups={})) == []
    assert early_stop_signals(replace(quiet, oom_kill=None), replace(quiet, oom_kill=9)) == []
    assert early_stop_signals(quiet, replace(quiet, oom_kill=None)) == []


@pytest.mark.parametrize(
    ("attr", "line", "avg10", "expected"),
    [
        ("psi_memory", "some", 4.99, []),
        ("psi_memory", "some", 5.0, ["psi_memory_some"]),
        ("psi_memory", "full", 0.49, []),
        ("psi_memory", "full", 0.5, ["psi_memory_full"]),
        ("psi_memory", "full", 5.0, ["psi_memory_full_shed", "psi_memory_full"]),
        ("psi_cpu", "some", 19.99, []),
        ("psi_cpu", "some", 20.0, ["psi_cpu_some"]),
        ("psi_io", "full", 90.0, []),  # IO is recorded, not a stop signal
    ],
)
def test_psi_thresholds(quiet, attr, line, avg10, expected):
    assert codes(early_stop_signals(quiet, with_psi(quiet, attr, line, avg10))) == expected


def test_missing_psi_gives_no_psi_signal(quiet):
    cur = replace(quiet, psi_memory=None, psi_cpu=None)
    assert early_stop_signals(quiet, cur) == []


def test_pressured_old_kernel_fixture():
    s = sample_linux(K510, [W1], statvfs=fake_statvfs())
    assert codes(early_stop_signals(None, s)) == ["psi_memory_some", "psi_memory_full"]
    later = replace(with_events(s, W1, high=260), oom_kill=4)
    assert codes(early_stop_signals(s, later)) == [
        "cgroup_high",
        "oom_kill",
        "psi_memory_some",
        "psi_memory_full",
    ]


def test_derived_adds_steal_and_stop_signals(quiet):
    assert quiet.derived(None) == {"cpu_steal_fraction": None, "stop_signals": []}
    cpu = quiet.cpu
    cur = replace(
        with_events(quiet, W1, high=13), cpu=replace(cpu, user=cpu.user + 900, steal=cpu.steal + 100)
    )
    assert cur.derived(quiet) == {
        "cpu_steal_fraction": pytest.approx(0.1),
        "stop_signals": [f"cgroup_high: {W1} memory.events high +1"],
    }
    assert cur.as_dict() == as_record(cur)


def test_recorder_records_linux_samples(tmp_path):
    t = [0.0]  # fake clock that moves only when the recorder sleeps
    out = tmp_path / "linux.jsonl"
    n = record_mod.record(
        lambda: sample_linux(K510, [W1], now=lambda: 7.0, statvfs=fake_statvfs()),
        out,
        interval_s=1.0,
        duration_s=2.0,
        clock=lambda: t[0],
        sleep=lambda dt: t.__setitem__(0, t[0] + dt),
        wall=lambda: 1.0,
    )
    lines = [json.loads(line) for line in out.read_text().splitlines()]
    samples = [x for x in lines if x["rec"] == "sample"]
    assert n == len(samples) == 2
    assert samples[0]["kind"] == "linux" and samples[0]["ts"] == 7.0
    assert samples[0]["stop_signals"][0].startswith("psi_memory_some")
    assert samples[1]["cpu_steal_fraction"] is None  # same counters twice: no time passed


# --------------------------------------------------------------------------- module rules


def test_main_prints_one_json_record(capsys):
    assert linux.main(["--root", str(K68), "--cgroup", "system.slice/orch-*.service"]) == 0
    rec = json.loads(capsys.readouterr().out)
    assert rec["kind"] == "linux"
    assert rec[f"cg[{W2}].memory_peak"] == GIB


def test_module_is_stdlib_only_and_never_shells_out():
    tree = ast.parse(Path(linux.__file__).read_text())
    imported = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    assert imported <= set(sys.stdlib_module_names) | {"__future__"}
    assert "subprocess" not in imported and "orch" not in imported


@pytest.mark.linux
def test_sample_real_host():
    s = sample_linux()
    assert s.mem_total and s.mem_available is not None
    assert s.ncpu and s.ncpu >= 1
    json.dumps(as_record(s))
