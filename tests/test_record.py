import dataclasses
import json
import os
import stat
import threading
import time
from pathlib import Path

import pytest

from orch.measure import linux
from orch.measure.mac import MacSample
from orch.measure.record import main, record, render_text, summarize

MiB = 1 << 20
GiB = 1 << 30


class FakeTime:
    """Monotonic clock, sleep and wall clock that move only when told to."""

    def __init__(self, wall0=1_800_000_000.0):
        self.t = 0.0
        self.wall0 = wall0
        self.sleeps = []

    def clock(self):
        return self.t

    def sleep(self, s):
        assert s > 0
        self.sleeps.append(s)
        self.t += s

    def wall(self):
        return self.wall0 + self.t


def lines(path: Path) -> list[dict]:
    return [json.loads(x) for x in path.read_text().splitlines()]


def counter_sample(ft: FakeTime, fail_on=(), interrupt_on=None, cost_s=0.0):
    calls = {"n": 0}

    def sample():
        calls["n"] += 1
        n = calls["n"]
        if n == interrupt_on:
            raise KeyboardInterrupt
        if n in fail_on:
            raise RuntimeError(f"sample {n} broke")
        ft.t += cost_s
        return {"ts": ft.wall(), "value": n}

    return sample


# ---------------------------------------------------------------- record


def test_record_writes_private_jsonl(tmp_path):
    ft = FakeTime()
    out = tmp_path / "new" / "dir" / "mac.jsonl"
    n = record(
        counter_sample(ft), out, interval_s=2.0, duration_s=10.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall
    )
    assert n == 5  # t = 0, 2, 4, 6, 8
    recs = lines(out)
    assert [r["rec"] for r in recs] == ["start"] + ["sample"] * 5 + ["stop"]
    assert recs[0]["interval_s"] == 2.0 and recs[0]["duration_s"] == 10.0
    assert [r["seq"] for r in recs[1:-1]] == [0, 1, 2, 3, 4]
    assert [r["ts"] - ft.wall0 for r in recs[1:-1]] == [0.0, 2.0, 4.0, 6.0, 8.0]
    assert recs[-1] == {"rec": "stop", "ts": ft.wall(), "reason": "duration", "samples": 5, "errors": 0}
    assert stat.S_IMODE(out.stat().st_mode) == 0o600
    assert stat.S_IMODE(out.parent.stat().st_mode) == 0o700
    assert stat.S_IMODE(out.parent.parent.stat().st_mode) == 0o700


def test_record_survives_a_failing_sample(tmp_path):
    ft = FakeTime()
    out = tmp_path / "r.jsonl"
    n = record(
        counter_sample(ft, fail_on={2}),
        out,
        duration_s=10.0,
        clock=ft.clock,
        sleep=ft.sleep,
        wall=ft.wall,
    )
    assert n == 4
    recs = lines(out)
    assert [r["rec"] for r in recs] == ["start", "sample", "error", "sample", "sample", "sample", "stop"]
    assert recs[2]["error"] == "RuntimeError: sample 2 broke"
    assert recs[-1]["errors"] == 1 and recs[-1]["samples"] == 4


def test_record_stops_on_keyboard_interrupt(tmp_path):
    ft = FakeTime()
    out = tmp_path / "r.jsonl"
    n = record(
        counter_sample(ft, interrupt_on=3),
        out,
        duration_s=100.0,
        clock=ft.clock,
        sleep=ft.sleep,
        wall=ft.wall,
    )
    assert n == 2
    assert lines(out)[-1]["reason"] == "interrupt"


def test_record_stops_on_event(tmp_path):
    ft = FakeTime()
    stop = threading.Event()
    inner = counter_sample(ft)

    def sample():
        d = inner()
        if d["value"] == 3:
            stop.set()
        return d

    out = tmp_path / "r.jsonl"
    n = record(sample, out, duration_s=100.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall, stop_event=stop)
    assert n == 3
    assert lines(out)[-1]["reason"] == "stop_event"


def test_record_waits_on_the_event_with_default_sleep(tmp_path):
    # With the real sleep this would wait 60 s; waiting on the event ends it at once.
    # The event is set only once record() is waiting on it, so n == 1 holds whatever
    # the scheduling.
    class WatchedEvent(threading.Event):
        def __init__(self):
            super().__init__()
            self.waiting = threading.Event()

        def wait(self, timeout=None):
            self.waiting.set()
            return super().wait(timeout)

    stop = WatchedEvent()

    def set_when_waiting():
        stop.waiting.wait(5.0)
        stop.set()

    setter = threading.Thread(target=set_when_waiting, daemon=True)
    out = tmp_path / "r.jsonl"
    t0 = time.monotonic()
    setter.start()
    try:
        n = record(lambda: {"v": 1}, out, interval_s=60.0, duration_s=600.0, stop_event=stop)
    finally:
        stop.set()
        setter.join(5.0)
    assert stop.waiting.is_set()
    assert n == 1
    assert time.monotonic() - t0 < 5.0
    assert lines(out)[-1]["reason"] == "stop_event"


def test_record_skips_missed_slots(tmp_path):
    ft = FakeTime()
    out = tmp_path / "r.jsonl"
    # Each sample takes 5 s with a 2 s interval: slots 2 and 4 are skipped, not replayed.
    n = record(
        counter_sample(ft, cost_s=5.0), out, duration_s=20.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall
    )
    starts = [r["ts"] - ft.wall0 - 5.0 for r in lines(out) if r["rec"] == "sample"]
    assert starts == [0.0, 6.0, 12.0, 18.0]
    assert n == 4


def test_record_refuses_a_shared_directory(tmp_path):
    shared = tmp_path / "shared"
    shared.mkdir()
    os.chmod(shared, 0o755)
    with pytest.raises(PermissionError):
        record(lambda: {"v": 1}, shared / "r.jsonl", duration_s=0.0)


def test_record_appends_and_tightens_existing_file(tmp_path):
    out = tmp_path / "r.jsonl"
    out.write_text('{"rec":"start","ts":1.0}\n')
    os.chmod(out, 0o644)
    ft = FakeTime()
    record(counter_sample(ft), out, duration_s=2.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall)
    assert stat.S_IMODE(out.stat().st_mode) == 0o600
    assert lines(out)[0] == {"rec": "start", "ts": 1.0}
    assert len(lines(out)) == 4


def make_mac(ts: float, swapins: int, **kw) -> MacSample:
    base = dict(
        ts=ts, page_size=16384, total=16 * GiB, wired=4 * GiB, active=3 * GiB, inactive=2 * GiB,
        free=256 * MiB, speculative=256 * MiB, purgeable=0, file_backed=1 * GiB, anonymous=3 * GiB,
        compressor_occupied=5 * GiB, compressor_stored=9 * GiB, pressure_level=2, pressure_name="warn",
        swapins=swapins, swapouts=0, swap_total=20 * GiB, swap_used=10 * GiB, compressor_segments=400,
        compressor_segment_limit=1000, disk_free=100 * GiB, disk_path="/", load1=1.0, ncpu=8,
        user_procs=100, maxprocperuid=4000, docker_vm_running=False,
    )  # fmt: skip
    base.update(kw)
    return MacSample(**base)


def test_record_mac_samples_get_h_and_rates(tmp_path):
    ft = FakeTime()
    k = {"n": 0}

    def sample():
        k["n"] += 1
        return make_mac(ft.wall(), swapins=1000 + 128 * k["n"])

    out = tmp_path / "mac.jsonl"
    record(sample, out, duration_s=6.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall)
    s = [r for r in lines(out) if r["rec"] == "sample"]
    assert len(s) == 3
    assert all(r["h"] == 1 * GiB for r in s)
    assert s[0]["swapin_bps"] is None
    assert s[1]["swapin_bps"] == s[2]["swapin_bps"] == 128 * 16384 / 2.0
    assert s[1]["compressor_segment_ratio"] == 0.4
    assert s[1]["pressure_name"] == "warn" and s[1]["docker_vm_kinds"] == []


def test_record_dataclass_sample_and_derive_hook(tmp_path):
    @dataclasses.dataclass
    class LinuxLike:
        ts: float
        mem_available: int

    ft = FakeTime()
    out = tmp_path / "r.jsonl"
    record(
        lambda: LinuxLike(ft.wall(), 5 * GiB),
        out,
        duration_s=4.0,
        clock=ft.clock,
        sleep=ft.sleep,
        wall=ft.wall,
        derive=lambda prev, cur: {"had_prev": prev is not None},
    )
    s = [r for r in lines(out) if r["rec"] == "sample"]
    assert [r["had_prev"] for r in s] == [False, True]
    assert s[0]["mem_available"] == 5 * GiB


def test_record_rejects_unrecordable_sample_as_error(tmp_path):
    ft = FakeTime()
    out = tmp_path / "r.jsonl"
    n = record(lambda: object(), out, duration_s=2.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall)
    assert n == 0
    assert lines(out)[1]["rec"] == "error"


# ------------------------------------------------------------- summarize


def synthetic_mac_record(path: Path) -> None:
    """200 samples, 2 s apart, with one 60 s gap after sample 149.

    pressure: normal 0-49, warn 50-119, normal 120-149, (gap), warn 150-199
    h: 1 GiB, 100 MiB during 60-119, one -2 GiB spike at 180
    swap_used: +1 MiB per sample, +50 MiB during the gap
    """
    out = [json.dumps({"rec": "start", "v": 1, "ts": 0.0, "interval_s": 2.0, "duration_s": 500.0})]
    for i in range(200):
        ts = 2.0 * i + (60.0 - 2.0 if i >= 150 else 0.0)
        used = 10 * GiB + (i + (50 if i >= 150 else 0)) * MiB
        rdt = None if i == 0 else (60.0 if i == 150 else 2.0)
        growth = None if rdt is None else (51 if i == 150 else 30) * MiB
        h = 100 * MiB if 60 <= i < 120 else 1 * GiB
        if i == 180:
            h = -2 * GiB
        out.append(
            json.dumps(
                {
                    "rec": "sample",
                    "seq": i,
                    "ts": ts,
                    "pressure_level": 2 if (50 <= i < 120 or i >= 150) else 1,
                    "pressure_name": "warn" if (50 <= i < 120 or i >= 150) else "normal",
                    "h": h,
                    "swap_used": used,
                    "swapin_bps": 5 * MiB if i == 100 else 0.0,
                    "swapout_bps": 3 * MiB if i == 101 else 0.0,
                    "swap_used_growth_per_min": growth,
                    "rate_dt_s": rdt,
                    "compressor_segments": 900 if i == 135 else (750 if 130 <= i < 140 else 500),
                    "compressor_segment_limit": 1000,
                    "anonymous": 5 * GiB if i == 77 else 2 * GiB,
                    "disk_free": 100 * GiB - i * MiB,
                    "docker_vm_running": i >= 190,
                    "docker_vm_footprint": 3 * GiB if i >= 190 else None,
                }
            )
        )
        if i == 20:
            out.append(json.dumps({"rec": "error", "ts": ts + 1, "error": "MeasureError: x"}))
    out.append("{not json")
    out.append(json.dumps({"rec": "stop", "ts": 500.0, "reason": "duration", "samples": 200, "errors": 1}))
    path.write_text("\n".join(out) + "\n")


def test_summarize_synthetic_mac_record(tmp_path):
    p = tmp_path / "rec.jsonl"
    synthetic_mac_record(p)
    s = summarize(p)
    assert (s.samples, s.errors, s.bad_lines, s.stop_reason) == (200, 1, 1, "duration")
    assert s.span_s == 456.0 and s.interval_s == 2.0
    assert (s.gap_count, s.gap_total_s) == (1, 60.0)
    assert s.longest_gaps[0].start_ts == 298.0

    assert s.headroom_key == "h"
    assert s.h_min == -2 * GiB
    assert s.h_p10 == 100 * MiB  # 20th of 200 sorted values
    assert s.h_p50 == 1 * GiB
    # The single -2 GiB spike does not move the rolling low-10% H; the 2-minute dip does.
    assert s.h_rolling_p10_min == 100 * MiB
    assert s.h_rolling_p10_min_ts == 358.0  # first full 5-minute window
    assert s.h_rolling_partial is False

    # normal: 50 samples * 2 s + 29 * 2 s (sample 149 is followed by the gap)
    # warn: 70 * 2 s before the gap + 49 * 2 s after (last sample counts 0)
    assert s.pressure_time_s == {"normal": 158.0, "warn": 238.0}
    assert s.warn_episodes == 2
    assert s.longest_warn_dwell_s == 140.0
    assert s.longest_warn_dwell_start_ts == 100.0

    assert s.swapin_bps_max == 5 * MiB and s.swapout_bps_max == 3 * MiB
    assert s.swap_over_start_s == 4.0  # samples 100 and 101
    assert s.swap_growth_per_min_max == 30 * MiB  # the across-gap value is ignored
    assert s.swap_growth_per_min_overall == pytest.approx(249 * MiB / 456.0 * 60.0)
    assert s.swap_growth_1h_max is None  # record shorter than an hour

    assert s.compressor_segment_ratio_max == 0.9
    assert s.segment_over_stop_s == 20.0 and s.segment_over_shed_s == 2.0
    assert s.anonymous_max == 5 * GiB
    assert s.disk_free_min == 100 * GiB - 199 * MiB
    assert s.vm_seen is True and s.vm_footprint_max == 3 * GiB
    assert s.other == {}

    text = render_text(s)
    assert "샘플 200개" in text and "가장 긴 연속 경고 2분 20초" in text
    assert "최솟값 -2.00 GiB" in text and "100.0 MiB" in text
    assert "측정 공백 1회" in text and "맥 안 VM 프로세스: 보임" in text


def test_summarize_hour_long_swap_growth(tmp_path):
    p = tmp_path / "rec.jsonl"
    # 2 hours at 60 s: +1 MiB/min for the first hour, +3 MiB/min for the second.
    rows = []
    used = 0
    for i in range(121):
        rows.append(json.dumps({"rec": "sample", "ts": 60.0 * i, "swap_used": used}))
        used += (1 if i < 60 else 3) * MiB
    p.write_text("\n".join(rows) + "\n")
    s = summarize(p)
    assert s.interval_s == 60.0
    assert s.swap_growth_1h_max == 180 * MiB
    assert s.swap_growth_per_min_overall == pytest.approx(240 * MiB / 120.0)


def test_summarize_linux_record_does_not_crash(tmp_path):
    p = tmp_path / "linux.jsonl"
    rows = [json.dumps({"rec": "start", "ts": 0.0, "interval_s": 5.0})]
    for i in range(30):
        rows.append(
            json.dumps(
                {
                    "rec": "sample",
                    "ts": 5.0 * i,
                    "mem_available": (8 - (i % 3)) * GiB,
                    "psi_memory_some_avg10": float(i % 7),
                    "psi_cpu_some_avg10": 1.5,
                    "oom_kill": 0,
                    "cgroups": {"w1": {"memory_current": 1}},
                }
            )
        )
    p.write_text("\n".join(rows) + "\n")
    s = summarize(p)
    assert s.samples == 30
    assert s.headroom_key == "mem_available"
    assert s.h_min == 6 * GiB
    assert s.pressure_time_s == {} and s.swapin_bps_max is None and s.vm_seen is None
    assert s.other["psi_memory_some_avg10"] == (0.0, 6.0)
    assert "MemAvailable" in render_text(s)


def test_summarize_empty_file(tmp_path):
    p = tmp_path / "empty.jsonl"
    p.write_text("")
    s = summarize(p)
    assert s.samples == 0 and s.h_min is None
    assert "샘플 0개" in render_text(s)


@pytest.mark.parametrize("window", [0.0, -5.0])
def test_summarize_rejects_a_non_positive_window(tmp_path, capsys, window):
    p = tmp_path / "empty.jsonl"
    p.write_text("")
    with pytest.raises(ValueError):
        summarize(p, rolling_window_s=window)
    with pytest.raises(SystemExit) as e:
        main(["summarize", str(p), "--window", str(window)])
    assert e.value.code == 2
    assert "--window must be positive" in capsys.readouterr().err


def test_record_then_summarize_roundtrip(tmp_path, capsys):
    ft = FakeTime()
    k = {"n": 0}

    def sample():
        k["n"] += 1
        level = 2 if 3 <= k["n"] <= 6 else 1
        return make_mac(ft.wall(), swapins=1000 * k["n"], pressure_level=level,
                        pressure_name={1: "normal", 2: "warn"}[level])  # fmt: skip

    out = tmp_path / "mac.jsonl"
    assert record(sample, out, duration_s=20.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall) == 10
    s = summarize(out)
    assert s.samples == 10 and s.stop_reason == "duration"
    assert s.longest_warn_dwell_s == 8.0 and s.warn_episodes == 1
    assert s.h_min == 1 * GiB
    assert s.h_rolling_partial is True  # 18 s of record, 300 s window
    assert main(["summarize", str(out)]) == 0
    assert "샘플 10개" in capsys.readouterr().out


def test_record_and_summarize_linux_sample(tmp_path):
    ft = FakeTime()
    k = {"n": 0}

    def sample():
        k["n"] += 1
        return linux.LinuxSample(
            ts=ft.wall(),
            mem_total=16 * GiB,
            mem_available=(6 + k["n"]) * GiB,
            mem_available_effective=4 * GiB,
        )

    out = tmp_path / "linux.jsonl"
    assert (
        record(sample, out, interval_s=5.0, duration_s=20.0, clock=ft.clock, sleep=ft.sleep, wall=ft.wall)
        == 4
    )
    s = summarize(out)
    assert s.samples == 4 and s.errors == 0
    assert s.headroom_key == "mem_available_effective" and s.h_min == 4 * GiB
    assert "MemAvailable" in render_text(s)


# ------------------------------------------------- Linux: steal, stop signals, CLI


LINUX_FIX = Path(__file__).resolve().parent / "fixtures" / "linux" / "synthetic_k6_8"


def test_summarize_linux_steal_and_stop_signals(tmp_path):
    p = tmp_path / "linux.jsonl"
    rows = [json.dumps({"rec": "start", "ts": 0.0, "interval_s": 5.0})]
    for i in range(6):
        signals = []
        if i in (2, 3):
            signals = ["cgroup_high: w1 high +3", "psi_memory_some: some avg10 7.0 >= 5.0"]
        if i == 4:
            signals = ["oom_kill: +1", "cgroup_oom_kill: w1 +1", "cgroup_high: w1 high +1"]
        rows.append(
            json.dumps(
                {
                    "rec": "sample",
                    "ts": 5.0 * i,
                    "mem_available": 8 * GiB,
                    "mem_available_effective": (3 + i) * GiB,
                    "cpu_steal_fraction": None if i == 0 else 0.01 * i,
                    "stop_signals": signals,
                }
            )
        )
    p.write_text("\n".join(rows) + "\n")
    s = summarize(p)
    assert s.headroom_key == "mem_available_effective" and s.h_min == 3 * GiB
    assert s.cpu_steal_max == pytest.approx(0.05) and s.cpu_steal_mean == pytest.approx(0.03)
    assert s.stop_signals_recorded is True
    assert s.stop_signal_counts == {
        "cgroup_high": 3,
        "psi_memory_some": 2,
        "oom_kill": 1,
        "cgroup_oom_kill": 1,
    }
    assert s.stop_signal_time_s["cgroup_high"] == 15.0 and s.stop_signal_time_s["oom_kill"] == 5.0
    assert "cpu_steal_fraction" not in s.other
    text = render_text(s)
    assert "CPU steal 비율 최대 5.0%" in text and "조기 정지 신호" in text
    assert "- cgroup_high: 3회, 15초" in text and "컨테이너 cgroup" in text


def test_summarize_linux_without_signals(tmp_path):
    p = tmp_path / "linux.jsonl"
    p.write_text(
        "\n".join(
            json.dumps({"rec": "sample", "ts": float(i), "mem_available": GiB, "stop_signals": []})
            for i in range(3)
        )
        + "\n"
    )
    s = summarize(p)
    assert s.stop_signals_recorded and s.stop_signal_counts == {} and s.cpu_steal_max is None
    assert "조기 정지 신호 없음" in render_text(s)


def test_mac_summary_says_nothing_about_linux_signals(tmp_path):
    p = tmp_path / "mac.jsonl"
    p.write_text(json.dumps({"rec": "sample", "ts": 1.0, "h": GiB}) + "\n")
    text = render_text(summarize(p))
    assert "조기 정지" not in text and "steal" not in text


def test_default_out_is_named_by_platform(monkeypatch, tmp_path):
    from orch.measure import record as rec

    monkeypatch.setenv("HOME", str(tmp_path))
    for platform in ("mac", "linux"):
        out = rec._default_out(platform)
        assert out.parent == tmp_path / ".local" / "state" / "agent-orchestrator" / "measure"
        assert out.name.startswith(platform + "-") and out.suffix == ".jsonl"
    assert rec._default_out().name.startswith("mac-")
    with pytest.raises(ValueError):
        rec._default_out("../x")


def test_linux_subcommand_records_a_captured_tree(tmp_path, capsys):
    import signal

    before = signal.getsignal(signal.SIGTERM)
    out = tmp_path / "rec" / "linux.jsonl"
    argv = ["linux", "--root", str(LINUX_FIX), "--cgroup", "system.slice/orch-*.service", "--out", str(out),
            "--hours", "0.0002", "--interval", "0.1"]  # fmt: skip
    assert main(argv) == 0
    assert signal.getsignal(signal.SIGTERM) is before
    recs = lines(out)
    assert recs[0]["rec"] == "start" and recs[-1]["rec"] == "stop" and recs[-1]["reason"] == "duration"
    samples = [r for r in recs if r["rec"] == "sample"]
    assert len(samples) >= 2
    assert samples[0]["kind"] == "linux" and samples[0]["mem_available"] is not None
    assert "cpu_steal_fraction" in samples[1] and isinstance(samples[1]["stop_signals"], list)
    assert any(k.startswith("cg[") for k in samples[0])
    assert stat.S_IMODE(out.stat().st_mode) == 0o600
    printed = capsys.readouterr().out
    assert "MemAvailable" in printed and "조기 정지 신호 없음" in printed


def test_linux_subcommand_refuses_off_linux_on_the_real_root(tmp_path, monkeypatch, capsys):
    import sys

    monkeypatch.setattr(sys, "platform", "darwin")
    out = tmp_path / "x.jsonl"
    assert main(["linux", "--out", str(out), "--hours", "0.0001"]) == 2
    assert not out.exists() and "needs Linux" in capsys.readouterr().err


def test_linux_help_has_the_unit_flags(capsys):
    with pytest.raises(SystemExit) as exc:
        main(["linux", "--help"])
    assert exc.value.code == 0
    text = capsys.readouterr().out
    for flag in ("--interval", "--hours", "--out", "--cgroup", "--root", "--container-cgroup", "--disk-path"):
        assert flag in text
