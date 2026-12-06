"""Host recorder and summarizer, platform independent (DESIGN §14 P0, §17.2, §17.3).

``record()`` appends JSON Lines to a private file:

* ``{"rec": "start", "ts", "interval_s", "duration_s", "platform", "v"}``
* ``{"rec": "sample", "seq", "ts", <sample fields>, <derived fields>}``
* ``{"rec": "error", "ts", "error"}`` when one sample fails (recording goes on)
* ``{"rec": "stop", "ts", "reason", "samples", "errors"}``

A sample is a dict, a dataclass, or an object with ``as_dict()``. If it also has
``derived(prev) -> dict`` (``MacSample``: H and swap rates; ``LinuxSample``: CPU
steal share and early-stop signals), those fields are merged in. ``summarize()``
reads whatever keys exist, so Mac and Linux records share one summary.

CLI: ``mac`` (2 s), ``linux`` (5 s, the remote VM rate of §17.2) and ``summarize``.
"""

from __future__ import annotations

import argparse
import bisect
import dataclasses
import json
import math
import os
import signal
import statistics
import sys
import threading
import time
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import IO, Any

from orch.measure.linux import signal_code
from orch.measure.mac import MacSample

RECORD_VERSION = 1

MiB = 1 << 20
GiB = 1 << 30

#: §17.3 start values for the swap admission check, read as binary units.
SWAP_RATE_START_BPS = 2 * MiB
SWAP_GROWTH_START_PER_MIN = 50 * MiB
#: §17.3 physical floor: stop admission at 0.7, shed at 0.85.
SEGMENT_STOP = 0.7
SEGMENT_SHED = 0.85
#: "Recent 3-5 minutes" for the low-10% H (§17.2). P0-CONFIRM: pick 180 or 300 s.
ROLLING_WINDOW_S = 300.0
ROLLING_MIN_SAMPLES = 10


# ---------------------------------------------------------------- recording


@contextmanager
def _open_private(path: Path) -> Iterator[IO[str]]:
    """Append-open ``path`` as 0600 inside a 0700 directory.

    Missing directories are created 0700. An existing parent that group or
    others can access is refused instead of chmod-ed (it may be shared).
    """
    parent = path.parent
    missing = []
    p = parent
    while not p.exists():
        missing.append(p)
        p = p.parent
    for d in reversed(missing):
        d.mkdir(mode=0o700)
        os.chmod(d, 0o700)
    if parent.stat().st_mode & 0o077:
        raise PermissionError(f"record directory must be private (chmod 700): {parent}")
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND
    flags |= getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
    fd = os.open(path, flags, 0o600)
    try:
        os.fchmod(fd, 0o600)
        f = os.fdopen(fd, "a", encoding="utf-8", buffering=1)
    except BaseException:
        os.close(fd)
        raise
    with f:
        yield f


def _json_default(o: Any) -> Any:
    if isinstance(o, (set, frozenset)):
        return sorted(o)
    return str(o)


def _dumps(obj: Mapping[str, Any]) -> str:
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False, allow_nan=False, default=_json_default)


def _as_dict(obj: Any) -> dict[str, Any]:
    if isinstance(obj, Mapping):
        return dict(obj)
    as_dict = getattr(obj, "as_dict", None)
    if callable(as_dict):
        return dict(as_dict())
    if dataclasses.is_dataclass(obj) and not isinstance(obj, type):
        return dataclasses.asdict(obj)
    raise TypeError(f"cannot record a {type(obj).__name__}")


def _describe(e: BaseException) -> str:
    return f"{type(e).__name__}: {e}"[:500]


def record(
    sample_fn: Callable[[], Any],
    out_path: str | os.PathLike[str],
    *,
    interval_s: float = 2.0,
    duration_s: float,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], Any] = time.sleep,
    wall: Callable[[], float] = time.time,
    stop_event: threading.Event | None = None,
    derive: Callable[[Any, Any], Mapping[str, Any]] | None = None,
) -> int:
    """Sample every ``interval_s`` for ``duration_s`` and append JSON Lines. Returns the sample count.

    Stops on the duration, on ``stop_event``, or on KeyboardInterrupt, and always
    writes a stop line. A failing sample becomes an error line. Slots missed
    because a sample was slow or the Mac slept are skipped, not replayed.
    With a ``stop_event`` and the default ``sleep``, waiting is on the event so
    a stop is seen at once.
    """
    if interval_s <= 0:
        raise ValueError("interval_s must be positive")
    if duration_s < 0:
        raise ValueError("duration_s must not be negative")
    if stop_event is not None and sleep is time.sleep:
        sleep = stop_event.wait
    path = Path(out_path)
    n = errors = 0
    reason = "duration"
    prev: Any = None
    with _open_private(path) as f:
        f.write(
            _dumps(
                {
                    "rec": "start",
                    "v": RECORD_VERSION,
                    "ts": wall(),
                    "interval_s": interval_s,
                    "duration_s": duration_s,
                    "platform": sys.platform,
                }
            )
            + "\n"
        )
        start = clock()
        deadline = start + duration_s
        next_t = start
        try:
            while True:
                if stop_event is not None and stop_event.is_set():
                    reason = "stop_event"
                    break
                now = clock()
                if now >= deadline:
                    break
                if now < next_t:
                    sleep(min(next_t, deadline) - now)
                    continue
                try:
                    cur = sample_fn()
                    d = _as_dict(cur)
                    if derive is not None:
                        extra = dict(derive(prev, cur))
                    elif callable(getattr(cur, "derived", None)):
                        extra = dict(cur.derived(prev))
                    else:
                        extra = {}
                    ts = d.pop("ts", None)
                    line = {"rec": "sample", "seq": n, "ts": ts if ts is not None else wall()}
                    line.update((k, v) for k, v in d.items() if k not in ("rec", "seq"))
                    line.update((k, v) for k, v in extra.items() if k not in ("rec", "seq", "ts"))
                    text = _dumps(line)
                except Exception as e:  # one bad sample must not end a 24 h record
                    errors += 1
                    text = _dumps({"rec": "error", "ts": wall(), "error": _describe(e)})
                else:
                    prev = cur
                    n += 1
                f.write(text + "\n")
                next_t += interval_s
                now = clock()
                if next_t < now:
                    next_t += math.ceil((now - next_t) / interval_s) * interval_s
        except KeyboardInterrupt:
            reason = "interrupt"
        except BaseException:
            reason = "error"
            raise
        finally:
            try:
                f.write(
                    _dumps({"rec": "stop", "ts": wall(), "reason": reason, "samples": n, "errors": errors})
                    + "\n"
                )
            except OSError:
                pass
    return n


# -------------------------------------------------------------- summarizing


@dataclass(frozen=True)
class Gap:
    start_ts: float
    length_s: float


@dataclass
class Summary:
    path: str
    samples: int = 0
    errors: int = 0
    bad_lines: int = 0
    first_ts: float | None = None
    last_ts: float | None = None
    span_s: float = 0.0
    interval_s: float | None = None
    stop_reason: str | None = None
    gap_count: int = 0
    gap_total_s: float = 0.0
    longest_gaps: list[Gap] = field(default_factory=list)
    #: "h" (Mac), "mem_available_effective" or "mem_available" (Linux), None when none.
    headroom_key: str | None = None
    h_min: float | None = None
    h_p10: float | None = None
    h_p50: float | None = None
    rolling_window_s: float = ROLLING_WINDOW_S
    #: Minimum over time of the low-10% H of the trailing window (§17.2).
    h_rolling_p10_min: float | None = None
    h_rolling_p10_min_ts: float | None = None
    #: True when the record is shorter than one window and the whole-record value is used.
    h_rolling_partial: bool = False
    pressure_time_s: dict[str, float] = field(default_factory=dict)
    warn_episodes: int = 0
    longest_warn_dwell_s: float = 0.0
    longest_warn_dwell_start_ts: float | None = None
    swapin_bps_max: float | None = None
    swapout_bps_max: float | None = None
    #: Time when a §17.3 swap start value (2 MiB/s, 50 MiB/min) was exceeded.
    swap_over_start_s: float = 0.0
    swap_growth_per_min_max: float | None = None
    swap_growth_per_min_overall: float | None = None
    #: Largest swap_used growth over a trailing hour; None when the record is shorter.
    swap_growth_1h_max: float | None = None
    compressor_segment_ratio_max: float | None = None
    segment_over_stop_s: float = 0.0
    segment_over_shed_s: float = 0.0
    anonymous_max: float | None = None
    disk_free_min: float | None = None
    vm_seen: bool | None = None
    vm_footprint_max: float | None = None
    #: Linux: CPU steal share between consecutive samples (§17.2).
    cpu_steal_max: float | None = None
    cpu_steal_mean: float | None = None
    #: Linux: the record carries early-stop signals (``stop_signals``, §17.3).
    stop_signals_recorded: bool = False
    #: Linux early-stop signal code -> samples that carried it, and the time they stand for.
    stop_signal_counts: dict[str, int] = field(default_factory=dict)
    stop_signal_time_s: dict[str, float] = field(default_factory=dict)
    #: (min, max) of numeric keys not covered above, e.g. Linux psi_* values.
    other: dict[str, tuple[float, float]] = field(default_factory=dict)


_DERIVED_KEYS = {
    "h",
    "compressor_headroom",
    "reclaimable_headroom",
    "compressor_segment_ratio",
    "swapin_bps",
    "swapout_bps",
    "swap_used_growth_per_min",
    "rate_dt_s",
    "cpu_steal_fraction",
}
_HEADROOM_KEYS = ("h", "mem_available_effective", "mem_available")
_COVERED = {f.name for f in dataclasses.fields(MacSample)} | _DERIVED_KEYS | {"seq", "ts", *_HEADROOM_KEYS}
_LEVEL_NAMES = {1: "normal", 2: "warn", 4: "critical"}


def _num(v: Any) -> float | None:
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        return None
    return float(v) if math.isfinite(v) else None


def percentile(sorted_vals: list[float], q: float) -> float:
    """Nearest-rank percentile of an ascending list (q in 0..1)."""
    if not sorted_vals:
        raise ValueError("empty")
    k = max(0, math.ceil(q * len(sorted_vals)) - 1)
    return sorted_vals[min(k, len(sorted_vals) - 1)]


def _rolling_low(
    points: list[tuple[float, float]], window_s: float, q: float = 0.1
) -> tuple[float | None, float | None, bool]:
    """Min over time of the q-quantile of the trailing ``window_s`` window.

    A window counts once the record is ``window_s`` long and the window holds
    ``ROLLING_MIN_SAMPLES``. A shorter record falls back to the whole-record
    value; the third item is then True.
    """
    if not points:
        return None, None, False
    t0 = points[0][0]
    win: list[float] = []
    i = 0
    best: float | None = None
    best_ts: float | None = None
    for t, v in points:
        bisect.insort(win, v)
        while points[i][0] <= t - window_s:
            del win[bisect.bisect_left(win, points[i][1])]
            i += 1
        if t - t0 >= window_s and len(win) >= ROLLING_MIN_SAMPLES:
            low = percentile(win, q)
            if best is None or low < best:
                best, best_ts = low, t
    if best is None:
        vals = sorted(v for _, v in points)
        return percentile(vals, q), points[-1][0], True
    return best, best_ts, False


def _pressure_name(s: Mapping[str, Any]) -> str | None:
    name = s.get("pressure_name")
    if isinstance(name, str) and name and name != "unknown":
        return name
    level = s.get("pressure_level")
    if isinstance(level, int) and not isinstance(level, bool):
        return _LEVEL_NAMES.get(level, f"level_{level}")
    return None


def _segment_ratio(s: Mapping[str, Any]) -> float | None:
    r = _num(s.get("compressor_segment_ratio"))
    if r is not None:
        return r
    used, limit = _num(s.get("compressor_segments")), _num(s.get("compressor_segment_limit"))
    return used / limit if used is not None and limit else None


def _max(cur: float | None, v: float | None) -> float | None:
    return v if cur is None or (v is not None and v > cur) else cur


def _min(cur: float | None, v: float | None) -> float | None:
    return v if cur is None or (v is not None and v < cur) else cur


def summarize(path: str | os.PathLike[str], *, rolling_window_s: float = ROLLING_WINDOW_S) -> Summary:
    """Summarize a record written by ``record()`` (Mac or Linux)."""
    if not rolling_window_s > 0:
        raise ValueError("rolling_window_s must be positive")
    summary = Summary(path=str(path), rolling_window_s=rolling_window_s)
    start: Mapping[str, Any] | None = None
    samples: list[dict[str, Any]] = []
    with open(path, encoding="utf-8") as f:
        for raw in f:
            if not raw.strip():
                continue
            try:
                obj = json.loads(raw)
            except ValueError:
                summary.bad_lines += 1
                continue
            if not isinstance(obj, dict):
                summary.bad_lines += 1
                continue
            rec = obj.get("rec", "sample")
            if rec == "start":
                start = start or obj
            elif rec == "stop":
                summary.stop_reason = obj.get("reason")
            elif rec == "error":
                summary.errors += 1
            elif rec == "sample" and _num(obj.get("ts")) is not None:
                samples.append(obj)
    samples.sort(key=lambda s: s["ts"])
    summary.samples = len(samples)
    if not samples:
        return summary

    ts = [float(s["ts"]) for s in samples]
    summary.first_ts, summary.last_ts = ts[0], ts[-1]
    summary.span_s = ts[-1] - ts[0]
    diffs = [b - a for a, b in zip(ts, ts[1:], strict=False) if b > a]
    interval = _num(start.get("interval_s")) if start else None
    if not interval:
        interval = statistics.median(diffs) if diffs else 2.0
    summary.interval_s = interval
    gap_threshold = max(3.0 * interval, interval + 5.0)

    # Time each sample stands for: until the next sample, or 0 across a gap.
    dt: list[float] = []
    gaps: list[Gap] = []
    for a, b in zip(ts, ts[1:], strict=False):
        if b - a > gap_threshold:
            gaps.append(Gap(a, b - a))
            dt.append(0.0)
        else:
            dt.append(b - a)
    dt.append(0.0)
    summary.gap_count = len(gaps)
    summary.gap_total_s = sum(g.length_s for g in gaps)
    summary.longest_gaps = sorted(gaps, key=lambda g: -g.length_s)[:10]

    # Headroom: Mac H, else Linux MemAvailable (cgroup-limited when recorded, §17.2).
    for key in _HEADROOM_KEYS:
        pts = [(t, v) for t, s in zip(ts, samples, strict=True) if (v := _num(s.get(key))) is not None]
        if pts:
            summary.headroom_key = key
            vals = sorted(v for _, v in pts)
            summary.h_min = vals[0]
            summary.h_p10, summary.h_p50 = percentile(vals, 0.1), percentile(vals, 0.5)
            low, low_ts, partial = _rolling_low(pts, rolling_window_s)
            summary.h_rolling_p10_min, summary.h_rolling_p10_min_ts, summary.h_rolling_partial = (
                low,
                low_ts,
                partial,
            )
            break

    # Pressure levels and the longest continuous warn dwell (§1 item 14).
    # A gap ends a run: the dwell is what was seen continuously.
    run_start = 0.0
    run_len = 0.0
    in_warn = False
    for i, s in enumerate(samples):
        name = _pressure_name(s)
        if name is not None:
            summary.pressure_time_s[name] = summary.pressure_time_s.get(name, 0.0) + dt[i]
        if name != "warn":
            in_warn = False
            continue
        if not in_warn:
            summary.warn_episodes += 1
            run_start, run_len = ts[i], 0.0
        run_len += dt[i]
        if run_len > summary.longest_warn_dwell_s:
            summary.longest_warn_dwell_s = run_len
            summary.longest_warn_dwell_start_ts = run_start
        in_warn = not (i + 1 < len(samples) and ts[i + 1] - ts[i] > gap_threshold)

    # Linux: CPU steal and early-stop signals (§17.2, §17.3).
    steals: list[float] = []
    for i, s in enumerate(samples):
        if (steal := _num(s.get("cpu_steal_fraction"))) is not None:
            steals.append(steal)
        reasons = s.get("stop_signals")
        if not isinstance(reasons, list):
            continue
        summary.stop_signals_recorded = True
        for code in sorted({signal_code(r) for r in reasons if isinstance(r, str)}):
            summary.stop_signal_counts[code] = summary.stop_signal_counts.get(code, 0) + 1
            summary.stop_signal_time_s[code] = summary.stop_signal_time_s.get(code, 0.0) + dt[i]
    if steals:
        summary.cpu_steal_max, summary.cpu_steal_mean = max(steals), statistics.fmean(steals)

    # Swap, compressor, anonymous, disk, VMs.
    swap_pts: list[tuple[float, float]] = []
    for i, s in enumerate(samples):
        sin, sout = _num(s.get("swapin_bps")), _num(s.get("swapout_bps"))
        growth, rdt = _num(s.get("swap_used_growth_per_min")), _num(s.get("rate_dt_s"))
        summary.swapin_bps_max = _max(summary.swapin_bps_max, sin)
        summary.swapout_bps_max = _max(summary.swapout_bps_max, sout)
        if rdt is not None and rdt <= gap_threshold:
            summary.swap_growth_per_min_max = _max(summary.swap_growth_per_min_max, growth)
            if (
                (sin or 0.0) > SWAP_RATE_START_BPS
                or (sout or 0.0) > SWAP_RATE_START_BPS
                or (growth or 0.0) > SWAP_GROWTH_START_PER_MIN
            ):
                summary.swap_over_start_s += rdt
        if (used := _num(s.get("swap_used"))) is not None:
            swap_pts.append((ts[i], used))
        ratio = _segment_ratio(s)
        summary.compressor_segment_ratio_max = _max(summary.compressor_segment_ratio_max, ratio)
        if ratio is not None and ratio >= SEGMENT_STOP:
            summary.segment_over_stop_s += dt[i]
        if ratio is not None and ratio >= SEGMENT_SHED:
            summary.segment_over_shed_s += dt[i]
        summary.anonymous_max = _max(summary.anonymous_max, _num(s.get("anonymous")))
        summary.disk_free_min = _min(summary.disk_free_min, _num(s.get("disk_free")))
        running = s.get("docker_vm_running")
        if isinstance(running, bool):
            summary.vm_seen = bool(summary.vm_seen) or running
        summary.vm_footprint_max = _max(summary.vm_footprint_max, _num(s.get("docker_vm_footprint")))
        for k, v in s.items():
            if k in _COVERED or (x := _num(v)) is None:
                continue
            lo, hi = summary.other.get(k, (x, x))
            summary.other[k] = (min(lo, x), max(hi, x))

    if len(swap_pts) >= 2 and swap_pts[-1][0] > swap_pts[0][0]:
        (t_a, u_a), (t_b, u_b) = swap_pts[0], swap_pts[-1]
        summary.swap_growth_per_min_overall = (u_b - u_a) / (t_b - t_a) * 60.0
        if t_b - t_a >= 3600.0:
            j0 = 0
            best = None
            for t, u in swap_pts:
                while swap_pts[j0][0] < t - 3600.0:
                    j0 += 1
                if t - t_a >= 3600.0:
                    best = _max(best, u - swap_pts[j0][1])
            summary.swap_growth_1h_max = best
    return summary


# --------------------------------------------------------------- rendering


def _fmt_bytes(v: float | None) -> str:
    if v is None:
        return "-"
    if abs(v) >= GiB:
        return f"{v / GiB:.2f} GiB"
    return f"{v / MiB:.1f} MiB"


def _fmt_rate(v: float | None) -> str:
    return "-" if v is None else f"{v / MiB:.2f} MiB/s"


def _fmt_dur(s: float | None) -> str:
    if s is None:
        return "-"
    s = int(round(s))
    h, rem = divmod(s, 3600)
    m, sec = divmod(rem, 60)
    parts = [f"{h}시간"] if h else []
    if m:
        parts.append(f"{m}분")
    if sec or not parts:
        parts.append(f"{sec}초")
    return " ".join(parts)


def _fmt_ts(ts: float | None) -> str:
    return "-" if ts is None else time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(ts))


def render_text(s: Summary) -> str:
    """Human summary in Korean."""
    out = [f"측정 기록 요약: {s.path}"]
    out.append(
        f"- 샘플 {s.samples}개, 오류 {s.errors}줄, 깨진 줄 {s.bad_lines}줄, "
        f"기간 {_fmt_dur(s.span_s)} (간격 {s.interval_s or 0:g}초), 종료 사유 {s.stop_reason or '-'}"
    )
    if s.samples == 0:
        return "\n".join(out)
    out.append(f"- 시작 {_fmt_ts(s.first_ts)}, 끝 {_fmt_ts(s.last_ts)}")
    if s.gap_count:
        g = s.longest_gaps[0]
        out.append(
            f"- 측정 공백 {s.gap_count}회, 합계 {_fmt_dur(s.gap_total_s)} "
            f"(가장 긴 공백 {_fmt_dur(g.length_s)}, {_fmt_ts(g.start_ts)}부터; 잠자기일 수 있음)"
        )
    else:
        out.append("- 측정 공백 없음")

    if s.headroom_key:
        label = {
            "h": "H (min(압축 여유, 회수 가능 여유))",
            "mem_available_effective": "MemAvailable (컨테이너 cgroup 기준 포함)",
        }.get(s.headroom_key, "MemAvailable")
        out.append(f"{label}")
        out.append(
            f"- 최솟값 {_fmt_bytes(s.h_min)}, 하위 10% {_fmt_bytes(s.h_p10)}, 중앙값 {_fmt_bytes(s.h_p50)}"
        )
        out.append(
            f"- 최근 {_fmt_dur(s.rolling_window_s)} 하위 10%의 최솟값 {_fmt_bytes(s.h_rolling_p10_min)} "
            f"({_fmt_ts(s.h_rolling_p10_min_ts)})"
            + (" — 기록이 창보다 짧아 전체 구간 값" if s.h_rolling_partial else "")
        )

    if s.pressure_time_s:
        total = sum(s.pressure_time_s.values()) or 1.0
        parts = [
            f"{name} {_fmt_dur(sec)} ({sec / total:.0%})"
            for name, sec in sorted(s.pressure_time_s.items(), key=lambda kv: -kv[1])
        ]
        out.append("압박 단계")
        out.append("- " + ", ".join(parts))
        out.append(
            f"- 경고 진입 {s.warn_episodes}회, 가장 긴 연속 경고 {_fmt_dur(s.longest_warn_dwell_s)}"
            + (f" ({_fmt_ts(s.longest_warn_dwell_start_ts)}부터)" if s.longest_warn_dwell_start_ts else "")
        )

    if s.swapin_bps_max is not None or s.swap_growth_per_min_overall is not None:
        out.append("스왑")
        out.append(
            f"- 스왑 인 최대 {_fmt_rate(s.swapin_bps_max)}, 스왑 아웃 최대 {_fmt_rate(s.swapout_bps_max)}"
        )
        out.append(
            f"- 사용량 증가: 분당 최대 {_fmt_bytes(s.swap_growth_per_min_max)}, "
            f"전체 평균 분당 {_fmt_bytes(s.swap_growth_per_min_overall)}, "
            f"1시간 최대 증가 {_fmt_bytes(s.swap_growth_1h_max)}"
        )
        out.append(f"- 입장 시작값(2 MiB/s, 분당 50 MiB) 초과 시간 {_fmt_dur(s.swap_over_start_s)}")

    if s.compressor_segment_ratio_max is not None:
        out.append(
            f"압축 세그먼트 사용률 최대 {s.compressor_segment_ratio_max:.2f} "
            f"(0.7 이상 {_fmt_dur(s.segment_over_stop_s)}, 0.85 이상 {_fmt_dur(s.segment_over_shed_s)})"
        )
    if s.anonymous_max is not None:
        out.append(f"비압축 익명 메모리 최대 {_fmt_bytes(s.anonymous_max)}")
    if s.disk_free_min is not None:
        out.append(f"디스크 남은 공간 최소 {_fmt_bytes(s.disk_free_min)}")
    if s.vm_seen is not None:
        seen = f"보임 (최대 점유 {_fmt_bytes(s.vm_footprint_max)})" if s.vm_seen else "보이지 않음"
        out.append(f"맥 안 VM 프로세스: {seen}")
    if s.cpu_steal_max is not None:
        out.append(f"CPU steal 비율 최대 {s.cpu_steal_max:.1%}, 평균 {s.cpu_steal_mean or 0.0:.1%}")
    if s.stop_signal_counts:
        out.append("조기 정지 신호 (나온 샘플 수, 이어진 시간)")
        for code in sorted(s.stop_signal_counts, key=lambda c: (-s.stop_signal_time_s.get(c, 0.0), c)):
            out.append(
                f"- {code}: {s.stop_signal_counts[code]}회, {_fmt_dur(s.stop_signal_time_s.get(code))}"
            )
    elif s.stop_signals_recorded:
        out.append("조기 정지 신호 없음")
    if s.other:
        out.append("기타 수치 (최소 / 최대)")
        for k in sorted(s.other):
            lo, hi = s.other[k]
            out.append(f"- {k}: {lo:g} / {hi:g}")
    return "\n".join(out)


# --------------------------------------------------------------------- CLI


def _default_out(platform: str = "mac") -> Path:
    """``~/.local/state/agent-orchestrator/measure/<platform>-<time>.jsonl``."""
    if not platform.isidentifier():
        raise ValueError(f"bad platform name {platform!r}")
    base = Path.home() / ".local" / "state" / "agent-orchestrator" / "measure"
    return base / (platform + time.strftime("-%Y%m%d-%H%M%S.jsonl"))


def _record_until_signal(sample_fn: Callable[[], Any], out: Path, *, hours: float, interval: float) -> int:
    """``record()`` that also stops on SIGTERM; the previous handler is restored."""
    stop = threading.Event()
    previous = signal.signal(signal.SIGTERM, lambda *_: stop.set())
    try:
        print(f"recording to {out} for {hours:g} h; Ctrl-C stops", file=sys.stderr)
        n = record(sample_fn, out, interval_s=interval, duration_s=hours * 3600, stop_event=stop)
    finally:
        signal.signal(signal.SIGTERM, previous)
    print(f"{n} samples written to {out}", file=sys.stderr)
    print(render_text(summarize(out)))
    return n


def main(argv: list[str] | None = None) -> int:
    """``python -m orch.measure.record mac|linux|summarize`` (P0 developer tool)."""
    ap = argparse.ArgumentParser(prog="python -m orch.measure.record")
    sub = ap.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("mac", help="record Mac memory every 2 s (no docker calls)")
    m.add_argument("--out", type=Path, default=None)
    m.add_argument("--hours", type=float, default=24.0)
    m.add_argument("--interval", type=float, default=2.0)
    lx = sub.add_parser("linux", help="record Linux MemAvailable, PSI and cgroups every 5 s (§17.2)")
    lx.add_argument("--out", type=Path, default=None)
    lx.add_argument("--hours", type=float, default=24.0)
    lx.add_argument("--interval", type=float, default=5.0, help="5 s on a remote VM, 2 s locally (§17.2)")
    lx.add_argument("--root", type=Path, default=Path("/"), help="filesystem root to read (default /)")
    lx.add_argument(
        "--cgroup",
        action="append",
        default=[],
        help="worker cgroup under /sys/fs/cgroup, globs allowed; repeatable",
    )
    lx.add_argument("--container-cgroup", default=None, help="cgroup that limits this container")
    lx.add_argument("--disk-path", default=None, help="path whose free space is recorded")
    sm = sub.add_parser("summarize", help="summarize a record file")
    sm.add_argument("path", type=Path)
    sm.add_argument("--window", type=float, default=ROLLING_WINDOW_S)
    args = ap.parse_args(argv)

    if args.cmd == "summarize":
        if not args.window > 0:
            sm.error("--window must be positive")
        print(render_text(summarize(args.path, rolling_window_s=args.window)))
        return 0

    if args.cmd == "linux":
        from orch.measure.linux import sample_linux

        if not sys.platform.startswith("linux") and Path(args.root) == Path("/"):
            print("linux recording needs Linux (or --root pointing at a captured tree)", file=sys.stderr)
            return 2
        root, cgroups = args.root, tuple(args.cgroup)

        def sample() -> Any:
            return sample_linux(
                root, cgroups, container_cgroup=args.container_cgroup, disk_path=args.disk_path
            )

        _record_until_signal(
            sample, args.out or _default_out("linux"), hours=args.hours, interval=args.interval
        )
        return 0

    from orch.measure.mac import MacSampler

    if sys.platform != "darwin":
        print("mac recording needs macOS", file=sys.stderr)
        return 2
    _record_until_signal(
        MacSampler(), args.out or _default_out("mac"), hours=args.hours, interval=args.interval
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
