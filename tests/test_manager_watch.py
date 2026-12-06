"""orch.manager.watch: the heartbeat watchdog launchd runs every 60 s (DESIGN §2.1)."""

from __future__ import annotations

import os
import signal
import subprocess
import sys
from pathlib import Path

import pytest

from orch.manager import watch
from orch.peercheck import ProcRow


def row(pid: int, args: str, uid: int | None = None) -> ProcRow:
    uid = os.getuid() if uid is None else uid
    return ProcRow(pid=pid, ppid=1, pgid=pid, uid=uid, tty=None, comm="python", args=args)


def test_decide_kills_only_a_live_manager_with_a_stale_heartbeat() -> None:
    base = dict(now=1000.0, started_at=0.0, pid=42, is_manager=True)
    assert not watch.decide(heartbeat_at=990.0, **base).kill
    stale = watch.decide(heartbeat_at=1000.0 - watch.STALE_S - 1, **base)
    assert stale.kill and stale.pid == 42 and "limit" in stale.reason
    # Before the first heartbeat the lock's age stands in.
    assert watch.decide(heartbeat_at=None, **base).kill
    assert not watch.decide(heartbeat_at=None, **{**base, "started_at": 950.0}).kill
    assert not watch.decide(heartbeat_at=None, **{**base, "started_at": None}).kill
    # Not a manager (pid reused, or none): never kill.
    assert not watch.decide(heartbeat_at=0.0, **{**base, "is_manager": False}).kill
    assert not watch.decide(heartbeat_at=0.0, **{**base, "pid": None}).kill


def test_read_lock_and_heartbeat(tmp_path: Path) -> None:
    lock = tmp_path / "manager.lock"
    assert watch.read_lock(lock) == (None, None)
    lock.write_text("4242\n", encoding="utf-8")
    pid, mtime = watch.read_lock(lock)
    assert pid == 4242 and mtime == pytest.approx(lock.stat().st_mtime)
    lock.write_text("1\n", encoding="utf-8")
    assert watch.read_lock(lock)[0] is None  # never pid 1
    lock.write_text("junk", encoding="utf-8")
    assert watch.read_lock(lock)[0] is None

    hb = tmp_path / "heartbeat"
    assert watch.read_heartbeat(hb) is None
    hb.write_text("4242 1700000000\n", encoding="utf-8")
    assert watch.read_heartbeat(hb) == 1700000000.0
    hb.write_text("", encoding="utf-8")
    assert watch.read_heartbeat(hb) == pytest.approx(hb.stat().st_mtime)

    # Symlinks are never followed.
    target = tmp_path / "elsewhere"
    target.write_text("4243 1700000000\n", encoding="utf-8")
    link = tmp_path / "link"
    link.symlink_to(target)
    assert watch.read_heartbeat(link) is None
    assert watch.read_lock(link) == (None, None)


def test_is_our_manager_checks_uid_and_command_line() -> None:
    me = os.getpid()
    assert watch.is_our_manager(me, table=lambda: {me: row(me, "python -m orch.manager")})
    assert not watch.is_our_manager(me, table=lambda: {me: row(me, "python -m something.else")})
    assert not watch.is_our_manager(
        me, table=lambda: {me: row(me, "python -m orch.manager", uid=os.getuid() + 1)}
    )
    assert not watch.is_our_manager(me, table=lambda: {})

    def broken() -> dict:
        raise OSError("no ps")

    assert not watch.is_our_manager(me, table=broken)
    p = subprocess.Popen([sys.executable, "-c", "pass"])
    p.wait(10)
    assert not watch.is_our_manager(p.pid, table=lambda: {p.pid: row(p.pid, "python -m orch.manager")})


class FakeProc:
    def __init__(self, dies_on: int | None) -> None:
        self.sent: list[int] = []
        self.alive = True
        self.dies_on = dies_on
        self.t = 0.0

    def kill(self, pid: int, sig: int) -> None:
        if not self.alive:
            raise ProcessLookupError(pid)
        if sig:
            self.sent.append(sig)
            if sig == self.dies_on or sig == signal.SIGKILL:
                self.alive = False

    def sleep(self, s: float) -> None:
        self.t += s

    def clock(self) -> float:
        return self.t


def test_stop_manager_terms_then_kills() -> None:
    soft = FakeProc(dies_on=signal.SIGTERM)
    assert watch.stop_manager(7, kill=soft.kill, sleep=soft.sleep, clock=soft.clock) == "terminated"
    assert soft.sent == [signal.SIGTERM]

    stuck = FakeProc(dies_on=None)
    assert (
        watch.stop_manager(7, grace_s=1.0, kill=stuck.kill, sleep=stuck.sleep, clock=stuck.clock) == "killed"
    )
    assert stuck.sent == [signal.SIGTERM, signal.SIGKILL] and stuck.t >= 1.0

    gone = FakeProc(dies_on=None)
    gone.alive = False
    assert watch.stop_manager(7, kill=gone.kill, sleep=gone.sleep, clock=gone.clock) == "gone"


def test_main_leaves_a_fresh_or_absent_manager_alone(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("ORCH_CONFIG_HOME", str(tmp_path / "c"))
    monkeypatch.setenv("ORCH_STATE_HOME", str(tmp_path / "s"))
    called: list[int] = []
    monkeypatch.setattr(watch, "stop_manager", lambda pid, **kw: called.append(pid) or "killed")
    assert watch.main([]) == 0  # no lock file
    paths = watch.Paths.default()
    paths.state_root.mkdir(parents=True)
    paths.manager_lock.write_text(f"{os.getpid()}\n", encoding="utf-8")
    paths.heartbeat.write_text(f"{os.getpid()} 1\n", encoding="utf-8")  # very stale
    os.utime(paths.manager_lock, (1, 1))  # an old lock too: a fresh one would win (R96)
    # This test process is not ``python -m orch.manager``: never stopped.
    assert watch.main([]) == 0 and not called
    monkeypatch.setattr(watch, "is_our_manager", lambda pid: True)
    assert watch.main([]) == 0 and called == [os.getpid()]
