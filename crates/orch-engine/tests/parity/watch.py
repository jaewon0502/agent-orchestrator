"""Reference decisions, state reads, grace periods and manager identity. All process calls are fakes."""

from __future__ import annotations

import json
import os
import signal
import sys
from dataclasses import asdict
from itertools import product
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, sys.argv[1])

from orch.manager import watch  # noqa: E402
from orch.peercheck import ProcRow  # noqa: E402


def decisions():
    stamps = [None, 0.0, 819.5, 820.0, 998.5, 999.5, 1001.0]
    for hb, started, pid, ours, limit in product(
        stamps, stamps, [None, 42], [False, True], [watch.STALE_S, 1.5]
    ):
        d = watch.decide(
            now=1000.0, heartbeat_at=hb, started_at=started, pid=pid, is_manager=ours, stale_s=limit
        )
        yield [hb, started, pid, ours, limit, asdict(d)]


def files(root: Path):
    for i, data in enumerate(
        [
            b"",
            b"junk",
            b"1 42",
            b"-2 1",
            b"42 1000.125\n",
            b"  +42\x1c9.5e-3 ",
            b"42 1__2",
            "４_２ １_２".encode(),
            b"\xff 12",
            b"\r\n" * 61 + b"42 0",
            ("\u3000" * 60 + "42 17").encode(),
        ]
    ):
        path = root / str(i)
        path.write_bytes(data)
        os.utime(path, (123.5, 123.5))
        yield [i, watch.read_lock(path), watch.read_heartbeat(path)]


def stop(grace, exit_at, gone_on):
    elapsed = 0.0
    sent = []

    def request(pid, sig):
        assert pid == 42
        if sig == gone_on or (sent and exit_at is not None and elapsed >= exit_at):
            raise ProcessLookupError(pid)
        if sig:
            sent.append(sig.name)

    def sleep(seconds):
        nonlocal elapsed
        elapsed += seconds

    outcome = watch.stop_manager(42, grace_s=grace, kill=request, sleep=sleep, clock=lambda: elapsed)
    return [grace, exit_at, gone_on.name if gone_on else None, sent, elapsed, outcome]


def identities(rows):
    """``is_our_manager`` for pid 42 of uid 501 with each ``[comm, args]`` row. Its ``os``
    is a fake while it runs, so the liveness probe reaches no process."""
    real, watch.os = watch.os, SimpleNamespace(kill=lambda pid, sig: None, getuid=lambda: 501)
    try:
        out = []
        for comm, args in rows:
            row = ProcRow(pid=42, ppid=1, pgid=42, uid=501, tty=None, comm=comm, args=args)
            out.append([comm, args, watch.is_our_manager(42, table=lambda row=row: {42: row})])
        return out
    finally:
        watch.os = real


json.dump(
    {
        "decisions": list(decisions()),
        "files": list(files(Path(sys.argv[2]))),
        "stops": [
            stop(watch.GRACE_S, 0.0, None),
            stop(1.0, 0.4, None),
            stop(watch.GRACE_S, None, None),
            stop(1.0, None, signal.SIGTERM),
            stop(1.0, None, signal.SIGKILL),
            stop(0.0, None, None),
        ],
        "identities": identities(json.loads(sys.argv[3])),
    },
    sys.stdout,
)
