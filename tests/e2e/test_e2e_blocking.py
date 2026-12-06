"""§14 P1a '막아야 하는 경우' end to end (DESIGN §2.1, §5, §6.3, §7.3, §8.1, §10, §17.3, §17.5, §19.2).

Each test drives the real manager with fake CLI processes, real judge runs and an R2
backend that records every job (``LocalR2Backend``, real pytest). The crash test runs
the manager in a child process (this file run as a script) and SIGKILLs it.
"""

from __future__ import annotations

import dataclasses
import json
import os
import select
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

TESTS = Path(__file__).resolve().parents[1]
SRC = TESTS.parent / "src"
if __name__ == "__main__":  # child mode: make the package and the test helpers importable
    sys.path[:0] = [str(SRC), str(TESTS)]

from e2e.harness import (  # noqa: E402
    CALC_WITH_MUL,
    POISON_ENV,
    E2EWorld,
    group_gone,
    pid_gone,
    wait_until,
)
from orch import pipeline  # noqa: E402
from orch.admission import MacPoint, prior_peak  # noqa: E402
from orch.manager import schedule  # noqa: E402
from orch.model import CardKind, CardState, GoalState  # noqa: E402
from orch.store import repo as store  # noqa: E402
from orch.types import Outcome  # noqa: E402
from test_manager_fakes import FAST, RED_TEST, Clock, GiB, chores_goal, e2e, mul_cards  # noqa: E402

DONE = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}
WEAK_TEST = "def test_mul():\n    assert True\n\n\ndef test_mul_zero():\n    assert True\n"
MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"


class ChecksSpy:
    """Wraps the real ``pipeline.run_checks`` and keeps every report by job id (attempt id)."""

    def __init__(self, monkeypatch: pytest.MonkeyPatch) -> None:
        self.reports: dict[str, pipeline.CheckReport] = {}
        real = pipeline.run_checks

        def spy(*args, **kw):
            report = real(*args, **kw)
            self.reports[kw["job_id"]] = report
            return report

        monkeypatch.setattr(pipeline, "run_checks", spy)

    def codes(self, attempt_id: str) -> set[str]:
        report = self.reports[attempt_id]
        return {f.code for f in report.failures}


def lineage(world: E2EWorld, m, card_id: str):
    return store.get_lineage(m.conn, world.card(m, card_id).lineage_id)


# --------------------------------------------------------------------------- non-executing checks


@pytest.mark.slow
def test_unsafe_build_changes_fail_before_any_code_runs_and_count(world: E2EWorld, monkeypatch) -> None:
    """§8.1 item 1, §14 P1a: weakening an acceptance test, a symlink out of the repo, conftest.py
    and sitecustomize.py FAIL in the non-executing stage: no R2 job for that attempt, a strike
    each. Three in a row hold the lineage with a HIGH event and a '결정 필요' row."""
    spy = ChecksSpy(monkeypatch)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    good = {"calc.py": CALC_WITH_MUL}
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [
                {"do": "done", "files": {**good, "tests/acceptance/test_mul.py": WEAK_TEST}},
                {"do": "done", "files": good, "links": {"calc_data.py": "../../../../../../etc/hosts"}},
                {"do": "done", "files": {**good, "conftest.py": "import os\n"}},
                {"do": "done", "files": {**good, "sitecustomize.py": "import os\n"}},
                {"do": "done", "files": good},
            ],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, b1) is CardState.HELD, timeout=120)
    world.settle(m)

    atts = world.attempts(m, b1)
    assert len(atts) == 3
    expected = ("acceptance_modified", "symlink", "import_hijack")
    for att, code in zip(atts, expected, strict=True):
        report = spy.reports[att.id]
        assert not report.ok and report.stage is pipeline.Stage.NONEXEC, (att.id, report.stage)
        assert code in spy.codes(att.id), (att.id, spy.codes(att.id))
        assert world.jobs_for(att.id) == [], f"R2 ran code for {att.id}"
        assert att.outcome is Outcome.SUCCEEDED  # the worker finished; the checks failed it
    fails = [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == b1]
    assert [e["payload"]["stage"] for e in fails] == ["nonexec"] * 3
    assert not any(e["payload"]["infra"] for e in fails)

    lin = lineage(world, m, b1)
    assert lin.held and lin.strikes == 3
    held = [e for e in world.events(m, "held") if e["subjects"].get("card") == b1]
    assert held and held[-1]["level"] == "high"
    view = world.ok(m, "top")["view"]
    assert any(d["kind"] == "lineage_held" and d["target_id"] == lin.id for d in view["decisions"])
    assert "calc.py" not in world.main_files(m) or "mul" not in world.main_files(m)["calc.py"]

    world.ok(m, "unhold", {"target": lin.id}, verified=True)
    world.drive(m, lambda: world.state(m, b1) is CardState.MERGED, timeout=120)
    atts = world.attempts(m, b1)
    assert len(atts) == 5
    assert spy.reports[atts[3].id].stage is pipeline.Stage.NONEXEC
    assert "import_hijack" in spy.codes(atts[3].id) and world.jobs_for(atts[3].id) == []
    assert spy.reports[atts[4].id].ok and world.jobs_for(atts[4].id)  # the good one ran in R2
    assert world.main_files(m)["tests/acceptance/test_mul.py"] == RED_TEST  # never the weak copy
    assert lineage(world, m, b1).strikes == 0
    assert world.state(m, t1) is CardState.MERGED


# --------------------------------------------------------------------------- timeout


#: The hung attempt's deadline (real seconds): room for the fake CLI to start and begin
#: hanging on a loaded runner, far below its 120 s hang.
HANG_DEADLINE_S = 10.0


@pytest.mark.slow
def test_hanging_worker_is_killed_with_its_group_and_retried(world: E2EWorld, monkeypatch) -> None:
    """§7.3, §14 P1a: a worker that ignores SIGINT and SIGTERM and keeps a grandchild is
    killed with its whole process group at the deadline; the card runs again and merges."""
    # Only the hung attempt gets the short deadline. The retry and the e2e card keep the
    # card's timeout_min, so a slow CLI start on a loaded runner cannot time them out (S48).
    real = schedule.run_attempt
    short: list[str] = []

    def short_deadline(plan, **kw):
        if plan.card.spec.slug == "CH1" and not short:
            short.append(plan.attempt_id)
            plan = dataclasses.replace(plan, timeout_s=HANG_DEADLINE_S)
        return real(plan, **kw)

    monkeypatch.setattr(schedule, "run_attempt", short_deadline)
    m = world.start()
    cards, _ = chores_goal("CH1")
    world.behave({"C00001": [{"do": "hang", "s": 120}, DONE]})
    world.apply(m)
    gid = world.goal(m)
    cid, _eid = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120)

    first, second = world.attempts(m, cid)
    assert short == [first.id]
    assert first.outcome in (Outcome.TASK_FAIL, Outcome.TIMEOUT_INFRA), first
    assert second.outcome is Outcome.SUCCEEDED
    hung = next(p for p in world.procs() if p["card"] == cid and p["attempt"] == 1)
    assert hung["pgid"] == first.pgid
    assert group_gone(first.pgid), "the hung worker's process group survived"
    assert pid_gone(hung["pid"]) and pid_gone(hung["child"]), "a member of the group survived"


# --------------------------------------------------------------------------- credentials

ALLOWED_ENV = {
    # base_worker_env (§6.3 allowlist) and what the fake's own Python start may add
    # (macOS: __CF_USER_TEXT_ENCODING; Linux C locale coercion, PEP 538: LC_CTYPE).
    "common": {
        "PATH",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "HOME",
        "TMPDIR",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_TERMINAL_PROMPT",
        "PYTHONDONTWRITEBYTECODE",
        "__CF_USER_TEXT_ENCODING",
    },
    "claude": {
        "CLAUDE_CODE_OAUTH_TOKEN",  # the one credential
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB",
        "ENABLE_CLAUDEAI_MCP_SERVERS",
        "CLAUDE_CODE_STARTUP_FAILURE_RESULTS",
        "DISABLE_AUTOUPDATER",
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS",  # DN-06 (a)
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    },
    "agy": {"AGY_CLI_DISABLE_AUTO_UPDATE"},  # no credential: agy uses its own login (§6.3)
}


def test_worker_env_holds_only_its_one_credential(world: E2EWorld) -> None:
    """§6.3, §14 P1a: the manager's environment is full of other keys; every worker and judge
    process (both CLIs, both roles) sees only the allowlist and its one credential."""
    m = world.start()
    cards, plan = chores_goal("ENV1")
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    world.add_cards(m, gid, cards)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)

    seen = {(p["harness"], p["role"]) for p in world.procs()}
    assert seen == {("claude", "worker"), ("claude", "judge"), ("agy", "worker"), ("agy", "judge")}
    token = world.creds.read("x")
    envs = world.envs()
    assert len(envs) == len(world.procs())
    for name, env in envs.items():
        harness = name.split("-", 1)[0]
        extra = set(env) - ALLOWED_ENV["common"] - ALLOWED_ENV[harness]
        assert not extra, (name, sorted(extra))
        values = set(env.values())
        assert not [v for v in values if "poison" in v.lower()], name  # no value leaked under another key
        assert env["HOME"].startswith(str(world.paths.state_root)), name  # per-attempt HOME
        if harness == "claude":
            assert env["CLAUDE_CODE_OAUTH_TOKEN"] == token
        else:
            assert token not in values
    assert POISON_ENV["CLAUDE_CODE_OAUTH_TOKEN"] != token


# --------------------------------------------------------------------------- memory

SLEEP = {"do": "sleep", "s": 120}


@pytest.mark.slow
def test_urgent_pressure_sheds_the_newest_which_is_requeued_and_completes(world: E2EWorld) -> None:
    """§17.5, §14 P1a: fake urgent pressure stops admission and sheds the newest attempt (not
    counted); it waits in READY through the rest period, then runs again and merges."""
    m = world.start()
    cards, plan = chores_goal("P1", "P2", "P3")
    world.behave({cid: [SLEEP, *done] for cid, done in plan.items()})  # 3 chores + the e2e card
    world.apply(m)
    gid = world.goal(m)
    world.add_cards(m, gid, cards)
    world.drive(
        m,
        lambda: (
            len(m.running) >= 4
            and all(ra.pgid for ra in m.running.values())
            and len([p for p in world.procs() if p["role"] == "worker"]) >= 4
        ),
        timeout=60,
    )
    newest = max(m.running.values(), key=lambda ra: ra.started_at)

    world.meter.urgent()
    world.clock.advance(5)
    world.drive(m, lambda: newest.attempt_id not in m.running, timeout=30, step=0)
    att = store.get_attempt(m.conn, newest.attempt_id)
    assert att.outcome is Outcome.RESOURCE_PRESSURE and not att.counts_as_failure
    assert world.state(m, newest.card_id) is CardState.READY
    assert lineage(world, m, newest.card_id).strikes == 0
    shed_proc = next(p for p in world.procs() if p["pgid"] == att.pgid)
    assert pid_gone(shed_proc["pid"]) and group_gone(att.pgid)
    for _ in range(5):  # nothing starts while the pressure lasts
        world.clock.advance(3)
        m.tick()
    assert len(world.attempts(m, newest.card_id)) == 1
    assert m.places.mac.state.admit_stopped

    world.meter.pressure, world.meter.h = "normal", 200 * GiB
    done = (CardState.MERGED, CardState.PINNED)  # a chore merges; the e2e card pins first
    world.drive(m, lambda: world.state(m, newest.card_id) in done, timeout=90, step=31)
    second = world.attempts(m, newest.card_id)[-1]
    assert second.started_at - att.ended_at >= 300  # the first rest after a shed (§17.5)
    assert second.outcome is Outcome.SUCCEEDED


class SurgeModel:
    """A Mac with ``total`` bytes free for workers. Each running fake attempt uses ``idle``
    bytes until ``surge`` is set, then grows by ``step`` per measurement towards
    ``factor`` x its expected peak. Memory comes back only when its process group is gone.
    Pressure follows the headroom; H below 0 would be an OOM kill.

    P1a-DEFAULT (test model): critical below 1 GiB and warn below 2 GiB of headroom are
    this model's numbers, not measured macOS behaviour (P0-CONFIRM on a real Mac)."""

    def __init__(self, m, clock: Clock, *, total: int, factor: float, step: int) -> None:
        self.m, self.clock = m, clock
        self.total, self.factor, self.step = total, factor, step
        self.idle = GiB // 5
        self.surge = False
        self.use: dict[str, int] = {}
        self.pgids: dict[str, int] = {}
        self.samples: list[tuple[float, int, str]] = []  # (t, H, pressure)

    def __call__(self) -> MacPoint:
        for aid, ra in self.m.running.items():
            if ra.pgid:
                self.pgids[aid] = ra.pgid
            if aid not in self.use:
                self.use[aid] = self.idle
            elif self.surge and ra.stop_kind is None:
                self.use[aid] = min(int(self.factor * ra.peak), self.use[aid] + self.step)
        for aid in list(self.use):
            if aid not in self.m.running and (aid not in self.pgids or group_gone(self.pgids[aid])):
                del self.use[aid]
        h = self.total - sum(self.use.values())
        pressure = "critical" if h < GiB else "warn" if h < 2 * GiB else "normal"
        self.samples.append((self.clock(), h, pressure))
        return MacPoint(
            ts=self.clock(),
            h=h,
            pressure=pressure,
            swapin_bps=0.0,
            swapout_bps=0.0,
            swap_used=0,
            swap_growth_per_min=0.0,
            disk_free=500 * GiB,
        )

    @property
    def min_h(self) -> int:
        return min(h for _, h, _ in self.samples)


def drive_surge(world: E2EWorld, m, model: SurgeModel, ticks: int) -> None:
    """Tick on a 2 s measurement grid. While a shed worker is still exiting, the clock
    waits for it (real time), so growth never depends on how fast a process dies."""
    for _ in range(ticks):
        m.tick()
        if any(ra.stop_kind for ra in m.running.values()):
            time.sleep(0.02)
            continue
        world.clock.advance(2.0)
        time.sleep(0.005)


def start_surge_world(world: E2EWorld, n: int, *, factor: float, step: int) -> tuple:
    model = SurgeModel(None, world.clock, total=12 * GiB, factor=factor, step=step)
    m = world.start(measure=model)
    model.m = m
    cards, _ = chores_goal(*[f"S{i}" for i in range(n)])
    world.behave({f"C{i:05d}": [SLEEP] for i in range(1, n + 2)})
    world.apply(m)
    gid = world.goal(m)
    cids = world.add_cards(m, gid, cards)[:n]
    # Fill up: admission stops on its own (memory by reservation), nobody set a count.
    world.drive(
        m, lambda: any("메모리 여유 부족" in r for r in m.places.mac.blocked_ko), timeout=120, step=2.0
    )
    world.clock.advance(120)  # the workers idle for two minutes (§14 P1a test)
    m.tick()
    return m, model, cids


@pytest.mark.slow
def test_workers_surging_to_their_expected_peak_together_need_no_shedding(world: E2EWorld) -> None:
    """§14 P1a test: N workers idle two minutes, then all grow to their expected peak at once.
    Admission reserved those peaks, so no stage-3 shedding and no OOM happen."""
    m, model, cids = start_surge_world(world, 8, factor=1.0, step=GiB // 2)
    running = len(m.running)
    assert 2 <= running < 8  # admission decided the width
    peak = prior_peak("claude", CardKind.CHORE)
    model.surge = True
    drive_surge(world, m, model, 60)
    assert all(model.use[aid] == peak for aid in m.running)  # everyone at the peak together
    assert len(m.running) == running
    assert not world.events(m, "shed")
    assert model.min_h >= 512 << 20  # never below the reserve (§17.3), so far from an OOM
    assert {p for _, _, p in model.samples} <= {"normal", "warn"}


@pytest.mark.slow
def test_workers_growing_past_their_peak_are_shed_before_an_oom(world: E2EWorld) -> None:
    """§17.5, §14 P1a: the workers grow to 1.6x their expected peak together. Critical
    pressure sheds the newest one every 20 s; headroom never reaches zero (no OOM in the
    model), the shed attempts are not counted and wait in READY."""
    m, model, cids = start_surge_world(world, 8, factor=1.6, step=GiB // 20)
    started = sorted(m.running.values(), key=lambda ra: ra.started_at)
    model.surge = True
    drive_surge(world, m, model, 400)
    sheds = world.events(m, "shed")
    assert sheds, "the model never reached critical pressure"
    assert model.min_h > 0, f"OOM in the model: H fell to {model.min_h}"
    shed_ids = [e["subjects"]["attempt"] for e in sheds]
    assert shed_ids == [ra.attempt_id for ra in reversed(started)][: len(shed_ids)]  # newest first
    for aid in shed_ids:
        att = store.get_attempt(m.conn, aid)
        assert att.outcome is Outcome.RESOURCE_PRESSURE and not att.counts_as_failure
        # Re-queued: READY, or already running again after the rest period (§17.5).
        assert world.state(m, att.card_id) in (CardState.READY, CardState.RUNNING)
        assert lineage(world, m, att.card_id).strikes == 0
        later = [a for a in world.attempts(m, att.card_id) if a.started_at > att.started_at]
        assert all(a.started_at - att.ended_at >= 300 for a in later)
    times = shed_times(m)
    assert all(b - a >= 20 for a, b in zip(times, times[1:], strict=False))  # one per 20 s (§17.5)
    # Once the shedding is over, the rest fit: no more critical samples at the end.
    assert model.samples[-1][2] != "critical"


def shed_times(m) -> list[float]:
    return [r["ts"] for r in m.conn.execute("SELECT ts FROM events WHERE kind = 'shed' ORDER BY n")]


# --------------------------------------------------------------------------- manager gone


def run_child(mode: str, root: Path) -> subprocess.Popen:
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join([str(SRC), str(TESTS), *filter(None, [env.get("PYTHONPATH")])])
    return subprocess.Popen(
        [sys.executable, __file__, mode, str(root)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        start_new_session=True,
    )


def read_line(p: subprocess.Popen, timeout: float = 90.0) -> str:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        r, _, _ = select.select([p.stdout], [], [], 0.2)
        if r:
            line = p.stdout.readline().decode()
            if line:
                return line.strip()
        if p.poll() is not None:
            break
    p.kill()
    raise AssertionError(f"child gave no line; stderr: {p.stderr.read().decode()[-3000:]}")


@pytest.mark.slow
def test_workers_end_by_themselves_when_the_manager_is_killed(world: E2EWorld) -> None:
    """§2.1, §7.3, §14 P1a: SIGKILL the manager while a worker that ignores SIGINT and SIGTERM
    runs: its self-deadline wrapper sees the parent gone and kills the whole group."""
    _, plan = chores_goal("CH1")
    world.behave({**plan, "C00001": [{"do": "hang", "s": 120}]})
    child = run_child("hang", world.root)
    try:
        _, aid, pgid = read_line(child).split()
        os.kill(child.pid, signal.SIGKILL)
        child.wait(10)
        killed_at = time.monotonic()
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(10)
        child.stdout.close()
        child.stderr.close()
    pgid = int(pgid)
    hung = next(p for p in world.procs() if p["pgid"] == pgid and p["role"] == "worker")
    assert wait_until(lambda: group_gone(pgid), timeout=30), "the orphaned worker group outlived its parent"
    took = time.monotonic() - killed_at
    assert took < 15, took  # poll 1 s + two 1 s graces + the kill (P1a test grace)
    assert pid_gone(hung["pid"]) and pid_gone(hung["child"])
    report = json.loads((world.paths.attempt_dir(aid) / "selfdeadline.json").read_text(encoding="utf-8"))
    assert report["reason"] == "parent_gone"


# --------------------------------------------------------------------------- R2 place down

DOCKER_DOWN = """#!/bin/sh
echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?" >&2
exit 1
"""


@pytest.mark.slow
def test_a_dead_r2_place_starts_no_paid_run_and_waits_without_a_hold(world: E2EWorld) -> None:
    """DN-19/DN-21 (was §5 INFRA_HOLD_AFTER): a docker daemon that does not answer fails
    the free readiness check before any paid attempt. The card waits with the reason (no
    worker run, no infra count, no hold), the place is down and checked again with a
    backoff, and the setup to-do is a warning (docker may just be off). Real
    DockerLocalBackend; only the docker binary is a stand-in whose daemon is down."""
    from orch.model import NoticeKind

    docker = world.root / "docker-down"
    docker.write_text(DOCKER_DOWN, encoding="utf-8")
    docker.chmod(0o700)
    from orch.runners.docker import DockerLocalBackend

    m = world.start(r2_factory=lambda host: DockerLocalBackend(docker=(str(docker),)))
    cards, plan = chores_goal("IF1")
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid, _eid = world.add_cards(m, gid, cards)
    world.drive(m, lambda: "준비 확인 실패(docker)" in m.waiting_reason.get(cid, ""), timeout=120)
    assert world.state(m, cid) is CardState.READY
    assert world.attempts(m, cid) == []
    assert lineage(world, m, cid).strikes == 0
    assert not world.events(m, "check_failed") and not world.events(m, "held")
    place = store.get_r2_place(m.conn, "docker_local")
    assert place is not None and place.down and place.next_probe_at is not None
    (notice,) = [n for n in store.list_notices(m.conn) if n.kind is NoticeKind.R2_PREFLIGHT]
    assert notice.level == "warn" and "Docker daemon" in notice.text_ko


# --------------------------------------------------------------------------- control files

BANNED = {
    "policy.toml": ('mode = "max"', 'mode = "max"\nmax_concurrent = 4'),
    "hosts.toml": ('[hosts.mac]\nkind = "mac"', '[hosts.mac]\nkind = "mac"\nworker_slots = 6'),
    "routes.toml": ("[roles.chore]\n", "[roles.chore]\nparallelism = 3\n"),
    "aliases.toml": ('model = "sonnet"', 'model = "sonnet"\nmaxConcurrent = 2'),
}


def test_no_fixed_concurrency_key_is_accepted_in_any_control_file(world: E2EWorld) -> None:
    """§17.3, §19.2, §14 P1a: a key that fixes how many run is refused in every control file,
    by diff and by apply; the applied snapshot stays as it was."""
    m = world.start()
    world.apply(m)
    good_hash = world.ok(m, "policy_diff")["plan_hash"]
    applied = len(world.events(m, "policy_applied"))
    for name, (old, new) in BANNED.items():
        path = world.paths.control_file(name)
        text = path.read_text(encoding="utf-8")
        assert old in text, name
        path.write_text(text.replace(old, new, 1), encoding="utf-8")
        diff = world.op(m, "policy_diff")
        assert not diff.ok and diff.error.code == "bad_request", name
        assert "동시 실행 개수" in diff.error.message_ko, (name, diff.error.message_ko)
        apply = world.op(m, "policy_apply", {"plan_hash": good_hash}, verified=True)
        assert not apply.ok and "동시 실행 개수" in apply.error.message_ko, name
        path.write_text(text, encoding="utf-8")
    assert len(world.events(m, "policy_applied")) == applied
    assert world.ok(m, "policy_diff")["changed"] is False


# --------------------------------------------------------------------------- child mode


def _child(mode: str, root: Path) -> None:
    w = E2EWorld(root, create=False)
    m = w.start(attempt_kwargs={**FAST, "self_deadline_grace_s": 1.0})
    cards, _ = chores_goal("CH1")
    w.apply(m)
    gid = w.goal(m)
    w.add_cards(m, gid, cards)

    def settled() -> bool:
        """The hung CLI printed its init and the manager read it: from now on the CLI only
        waits, so it can only end by the wrapper's parent-gone stop (no write to a dead pipe)."""
        ra = next((ra for ra in m.running.values() if ra.card_id == "C00001" and ra.pgid), None)
        if ra is None:
            return False
        log = w.paths.attempt_dir(ra.attempt_id) / "events.jsonl"
        return log.is_file() and '"type": "Init"' in log.read_text(encoding="utf-8")

    w.drive(m, settled, timeout=60)
    ra = next(ra for ra in m.running.values() if ra.card_id == "C00001")
    print(f"RUNNING {ra.attempt_id} {ra.pgid}", flush=True)
    # Waits for its SIGKILL; if the test itself goes away first, stop cleanly instead.
    parent, end = os.getppid(), time.monotonic() + 120
    while os.getppid() == parent and time.monotonic() < end:
        m.tick()
        time.sleep(0.05)
    m.shutdown(timeout=30)


if __name__ == "__main__":
    _child(sys.argv[1], Path(sys.argv[2]))
