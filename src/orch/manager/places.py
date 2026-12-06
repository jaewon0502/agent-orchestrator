"""Places, measurement and admission for the manager (DESIGN §17.1-17.5).

P1a has one place for R1 workers: the Mac. Per place the manager keeps one
``ShedController`` (stages 0-3, shedding, rest after a shed) and one
``AdmissionGate`` (wait after each admission), and a window of recent points
for ``decide_mac``. Everything here runs on the manager's main thread.

No fixed concurrency count exists anywhere: how many workers run is decided by
the measurements and the reservations of the running attempts (§17.3).
"""

from __future__ import annotations

from collections import deque
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field, replace

from orch import admission
from orch.admission import (
    AdmissionGate,
    Decision,
    MacPoint,
    Mode,
    Reservation,
    ShedController,
    ShedState,
)
from orch.human.render import PlaceView

MAC_PLACE = "mac"
#: Window kept for decide_mac: the disk floor looks one hour back (§17.3).
WINDOW_S = admission.SWAP_GROWTH_LOOKBACK_S
#: P1a-DEFAULT: the Mac is sampled once per §17.2 period, not on every tick.
SAMPLE_PERIOD_S = admission.MAC_PERIOD_S

_NO_DATA_KO = "측정값이 없어 새 작업을 시작하지 않습니다"
_GATE_KO = "방금 시작한 작업자가 자리 잡기를 기다립니다"
_MAC_OFF_KO = "hosts.toml에서 맥이 꺼져 있어 새 작업을 시작하지 않습니다"


@dataclass
class PlaceState:
    host_id: str
    kind: str
    ctl: ShedController
    gate: AdmissionGate = field(default_factory=AdmissionGate)
    window: deque[MacPoint] = field(default_factory=deque)
    point: MacPoint | None = None
    state: ShedState | None = None
    sampled_at: float | None = None
    #: Why the last admission was refused (shown in `orch top`).
    blocked_ko: tuple[str, ...] = ()


class Places:
    """The Mac place: measurement window, §17.5 shed stages and the admission gate."""

    def __init__(self, measure: Callable[[], MacPoint | None], *, mode: Mode = Mode.MAX) -> None:
        self.measure = measure
        self.mac = PlaceState(host_id=MAC_PLACE, kind="mac", ctl=ShedController(MAC_PLACE, mode=mode))
        #: hosts.toml ``[hosts.mac] enabled`` of the applied config (on until turned off).
        self.mac_enabled = True
        #: Configured memory of the Mac-hosted VMs in use, bytes (§17.4); 0 when none.
        self.vm_size = 0

    def set_mode(self, mode: Mode) -> None:
        self.mac.ctl.mode = mode

    def due(self, now: float) -> bool:
        """``sample(now, ...)`` will take a new point (a period passed, or no state yet)."""
        st = self.mac
        return st.sampled_at is None or now - st.sampled_at >= SAMPLE_PERIOD_S or st.state is None

    def sample(self, now: float, reservations: Sequence[Reservation]) -> ShedState | None:
        """Take one point when a period passed and feed the shed controller."""
        st = self.mac
        if not self.due(now):
            return st.state
        st.sampled_at = now
        try:
            point = self.measure()
        except Exception:  # a broken sampler means no data: admission stays closed
            point = None
        if point is None:
            st.point = None
            # Shedding goes on for a while when the last point was stage 3 (§17.5).
            st.state = st.ctl.on_missing(now)
            return st.state
        if point.ts > now:
            # The sampler stamps its own clock after the tick read ``now``; a point from
            # "the future" would be ignored as unusable (§17.2 window) and close admission.
            point = replace(point, ts=now)
        st.point = point
        st.window.append(point)
        while st.window and st.window[0].ts < now - WINDOW_S:
            st.window.popleft()
        st.state = st.ctl.update(point, now, reservations=reservations)
        return st.state

    def admit(self, now: float, reservations: Sequence[Reservation], new_peak: int) -> Decision:
        """May one more worker start at the Mac now (§17.3, §17.5)? Records the reasons."""
        st = self.mac
        dec = self._decide(st, now, reservations, new_peak)
        st.blocked_ko = () if dec.admit else tuple(dec.reasons_ko)
        return dec

    def _decide(
        self, st: PlaceState, now: float, reservations: Sequence[Reservation], new_peak: int
    ) -> Decision:
        if not self.mac_enabled:
            return Decision(admit=False, reasons_ko=(_MAC_OFF_KO,), numbers={})
        if st.state is None or st.point is None:
            return Decision(admit=False, reasons_ko=(_NO_DATA_KO,), numbers={})
        if st.state.admit_stopped:
            return Decision(admit=False, reasons_ko=st.state.reasons_ko or ("메모리 압박",), numbers={})
        if not st.gate.may_decide(now):
            return Decision(admit=False, reasons_ko=(_GATE_KO,), numbers={})
        held = admission.readmit_held_back(st.state, reservations, new_peak)
        held += admission.mac_vm_held_back(st.point, self.vm_size)
        return admission.decide_mac(list(st.window), reservations, new_peak, st.ctl.mode, now, held_back=held)

    def record_shed(self, now: float) -> None:
        self.mac.ctl.record_shed(now)
        # The cached state is reused until the next sample; it must not shed again before
        # then, or a tick shorter than the sample period sheds more than one in 20 s (§17.5).
        if self.mac.state is not None and self.mac.state.shed_now:
            self.mac.state = replace(self.mac.state, shed_now=False)

    def views(self) -> list[PlaceView]:
        st = self.mac
        p = st.point
        reasons = st.blocked_ko or (st.state.reasons_ko if st.state is not None else ())
        return [
            PlaceView(
                host_id=st.host_id,
                kind=st.kind,
                free_bytes=p.h if p is not None else None,
                pressure=p.pressure if p is not None else None,
                blocked_reasons_ko=tuple(reasons),
            )
        ]
