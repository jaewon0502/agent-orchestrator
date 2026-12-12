"""Drive the frozen Mac place with scripted measurements and a synthetic clock."""

from __future__ import annotations

import json
import sys
from dataclasses import asdict

sys.path.insert(0, sys.argv[1])

from orch.admission import GiB, MacPoint, Mode, Reservation  # noqa: E402
from orch.manager.places import Places  # noqa: E402


class Trace:
    def __init__(self, name: str, mode: Mode = Mode.MAX):
        self.name = name
        self.mode = mode
        self.reads = 0
        self.places = Places(self.measure, mode=mode)
        self.steps = []

    def measure(self):
        self.reads += 1
        return self.point

    def tick(
        self,
        now: float,
        pressure: str | None = "normal",
        *,
        sample=True,
        shed=False,
        mode=None,
        enabled=None,
        vm_size=None,
        gate=None,
        reservations=(),
        h=8 * GiB,
        ts=None,
        **fields,
    ):
        p = self.places
        if enabled is not None:
            p.mac_enabled = enabled
        if vm_size is not None:
            p.vm_size = vm_size
        if mode is not None:
            p.set_mode(mode)
        if gate:
            action, attempt = gate
            method = getattr(p.mac.gate, "record_" + action)
            if action in ("stable", "admit"):
                method(attempt, now)
            else:
                method(attempt)

        claims = [
            Reservation(attempt_id=str(i), expected_peak=peak, current=used)
            for i, (peak, used) in enumerate(reservations)
        ]
        self.point = (
            None
            if pressure is None
            else MacPoint(ts=now if ts is None else ts, h=h, pressure=pressure, **fields)
        )
        due = p.due(now)
        state = p.sample(now, claims) if sample else None
        if shed:
            assert state and state.shed_now
            p.record_shed(now)
        peaks = [GiB // 2, GiB, 2 * GiB, 4 * GiB]
        facts = asdict(state) if state else None
        if facts:
            facts["reasons"] = len(facts.pop("reasons_ko"))
        expected = {
            "due": due,
            "state": facts,
            "due_after": p.due(now),
            "admit": [(p.admit(now, claims, peak).admit, len(p.mac.blocked_ko)) for peak in peaks],
            "reads": self.reads,
        }
        self.steps.append(
            {
                "now": now,
                "point": asdict(self.point) if self.point else None,
                "sample": sample,
                "shed": shed,
                "mode": mode,
                "enabled": enabled,
                "vm_size": vm_size,
                "gate": gate,
                "reservations": reservations,
                "peaks": peaks,
                "expected": expected,
            }
        )


sampling = Trace("no data, future timestamps, caching, disabled and stale")
sampling.tick(0, sample=False)
sampling.tick(1, None)
sampling.tick(1.25, ts=1.253)
sampling.tick(3.249, "critical")  # cached point, no measurement
sampling.tick(3.25, "warn", enabled=False)
sampling.tick(3.5, enabled=True)
sampling.tick(3.75, mode=Mode.NORMAL)
sampling.tick(4, mode=Mode.MAX)
sampling.tick(9.25, sample=False)
sampling.tick(9.26, sample=False)
sampling.tick(10, None)
sampling.tick(10.1, ts=11)

gate = Trace("admission gate stability, end and timeout")
gate.tick(0)
gate.tick(1, gate=("admit", "A1"))
gate.tick(2, gate=("stable", "A1"))
gate.tick(31.9, gate=("unstable", "A1"))
gate.tick(32, gate=("stable", "A1"))
gate.tick(61.9)
gate.tick(62)
gate.tick(63, gate=("admit", "A2"))
gate.tick(64, gate=("ended", "A2"))
gate.tick(65, gate=("admit", "A3"))
gate.tick(184.9)
gate.tick(185)

memory = Trace("VM and running reservations")
memory.tick(0, h=2 * GiB, vm_running=True, vm_footprint=GiB // 2)
memory.tick(0.1, vm_size=2 * GiB)
memory.tick(2, h=2 * GiB, vm_running=False)
memory.tick(4, h=2 * GiB, reservations=[(GiB, GiB // 2)])
memory.tick(6, h=2 * GiB, reservations=[(3 * GiB, GiB)])
memory.tick(8)
memory.tick(68)
memory.tick(190, load1=12, ncpu=8)
memory.tick(192, user_procs=750, proc_limit=1000)

pressure = Trace("pressure stages and clearing without shedding", Mode.NORMAL)
pressure.tick(0, "warn")
pressure.tick(180, "warn", h=7 * GiB)
pressure.tick(182, "critical")
pressure.tick(184)
pressure.tick(242)
pressure.tick(244)

rest = Trace("shed interval, escalating rest and readmission margin")
rest.tick(0, "critical", shed=True)
rest.tick(0.1, "critical")  # cached shed_now cleared by record_shed
rest.tick(18, "critical")
rest.tick(20, "critical", shed=True)
rest.tick(22)
rest.tick(318)
rest.tick(320, reservations=[(GiB, GiB)])
rest.tick(322, compressor_ratio=0.86, shed=True)
rest.tick(324)
rest.tick(920)
rest.tick(922)
rest.tick(3922)
rest.tick(3924)

missing = Trace("missing data after critical pressure")
missing.tick(0, "critical", shed=True)
for t in range(10, 131, 10):
    missing.tick(t, None, shed=t <= 120 and t % 20 == 0)
missing.tick(130.1, None)
missing.tick(130.2)

disk = Trace("disk floor uses an inclusive hour of swap history")
disk.tick(0, swap_used=0, disk_free=20 * GiB)
disk.tick(3600, swap_used=12 * GiB, disk_free=20 * GiB)
disk.tick(3602, swap_used=12 * GiB, disk_free=20 * GiB)
disk.tick(3662, swap_used=12 * GiB, disk_free=20 * GiB)

traces = (sampling, gate, memory, pressure, rest, missing, disk)
json.dump([(t.name, t.mode, t.steps) for t in traces], sys.stdout)
