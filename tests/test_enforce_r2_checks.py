"""Code enforcement 2026-12-06, lane R2 checks: DN-13, DN-19, DN-21, DN-32, DN-40.

Fakes only: docker and ssh are stand-in exec functions, R2 jobs run on ``LocalR2Backend``
(tests/r2_local.py), workers are the fake CLIs of tests/test_manager_fakes.py.
"""

from __future__ import annotations

import dataclasses
import time
from pathlib import Path
from typing import Any

import pytest

from orch import protected as prot
from orch.checks.criteria import CommandPlan
from orch.checks.junit import CaseResult, CaseStatus, JUnitReport
from orch.manager import r2places
from orch.manager.repos import DEFAULT_FULL_TEST, MAIN_REF
from orch.model import CardState, CheckOutcome, CheckPurpose, NoticeKind
from orch.pipeline import Baseline, CommandRun, JobRuns
from orch.runners import docker as dk
from orch.runners.base import CommandResult, R2Job, R2Result
from orch.runners.remote import RemoteDockerBackend
from orch.store import repo as store
from r2_local import LocalR2Backend
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

IMAGE_ID = "sha256:" + "ab" * 32


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


# --------------------------------------------------------------------------- DN-32


def _probe_out(extra: str = "") -> str:
    lines = [f"IMPORTED {cfg} root tomllib" for cfg in ("ini", "pyproject", "pytesttoml")]
    return "\n".join([*lines, "IMPORTED ini src zipimport", "IMPORTED ini root newshadow", extra, "DONE", ""])


def test_shadow_probe_output_is_parsed_and_only_adds_to_the_builtin_lists() -> None:
    names = prot.parse_shadow_probe(_probe_out("IMPORTED bogus root x\nIMPORTED ini root ../etc"))
    assert names == ("newshadow", "src/zipimport", "tomllib")
    with pytest.raises(ValueError):
        prot.parse_shadow_probe("IMPORTED ini root tomllib\n")  # never finished
    with pytest.raises(ValueError):
        prot.parse_shadow_probe("IMPORTED ini root tomllib\nDONE\n")  # two configs saw nothing
    assert not prot.is_shadow_module("newshadow.py")
    assert prot.is_shadow_module("newshadow.py", shadow_names=names)
    assert prot.is_shadow_module("src/zipimport.py", shadow_names=names)
    assert not prot.is_shadow_module("src/newshadow.py", shadow_names=names)  # root only
    # A measured list never removes a built-in name.
    assert prot.is_shadow_module("tomllib.py", shadow_names=())
    assert prot.is_import_hijack("newshadow.py", shadow_names=names)
    assert not prot.is_import_hijack("newshadow.py", shadow=False, shadow_names=names)
    assert "tomllib" in prot.BUILTIN_SHADOW_NAMES
    assert prot.SHADOW_PROBE_SCRIPT.startswith("set -u") and "python3 -m pytest" in prot.SHADOW_PROBE_SCRIPT


# --------------------------------------------------------------------------- DN-19 runner


class FakeDocker:
    """docker for ``DockerFlow.preflight``: answers info and image inspect; the R2 job
    itself is replaced by ``job_result``."""

    def __init__(
        self, *, info_rc: int = 0, image_rc: int = 0, tools: str = "", ssh_rc: int | None = None
    ) -> None:
        self.info_rc, self.image_rc, self.tools, self.ssh_rc = info_rc, image_rc, tools, ssh_rc
        self.calls: list[list[str]] = []

    def __call__(self, argv: Any, **kw: Any) -> tuple[int, bytes, bytes]:
        argv = list(argv)
        self.calls.append(argv)
        if self.ssh_rc is not None:
            return self.ssh_rc, b"", b"ssh: connect refused"
        text = " ".join(argv)
        if " info " in f" {text} ":
            return (
                self.info_rc,
                b'["name=seccomp","name=rootless"]',
                b"Cannot connect" if self.info_rc else b"",
            )
        if "image inspect" in text:
            return (self.image_rc, IMAGE_ID.encode() if not self.image_rc else b"", b"No such image")
        return 0, b"", b""


def _job_result(tools: str, *, infra: str | None = None) -> Any:
    def run(job: R2Job) -> R2Result:
        assert job.commands[0].argv[:2] == ("sh", "-c") and "--network" not in job.commands[0].argv
        if infra is not None:
            return R2Result(job_id=job.job_id, results=(), infra_error=infra)
        cr = _cr(job.commands[0].argv, tools.encode())
        return R2Result(job_id=job.job_id, results=(cr,))

    return run


ALL_TOOLS = "tar 1\ntimeout 1\nhead 1\npython3 1\npytest 1\n"


def _cr(argv: Any, junit: bytes) -> CommandResult:
    return CommandResult(
        argv=tuple(argv),
        exit_code=0,
        timed_out=False,
        junit=junit,
        stdout_tail="",
        stderr_tail="",
        duration_s=0.1,
    )


def test_preflight_walks_docker_image_container_and_tools(tmp_path: Path) -> None:
    fake = FakeDocker()
    b = dk.DockerLocalBackend(exec_fn=fake)
    b.run = _job_result(ALL_TOOLS)  # type: ignore[method-assign]
    res = b.preflight("orch-r2:local", heads=("npm", "bad name"), tmp_dir=tmp_path)
    assert res.ok and res.image_id == IMAGE_ID and res.rootless is True
    assert res.tools == {"tar": True, "timeout": True, "head": True, "python3": True, "pytest": True}
    assert not list(tmp_path.iterdir())  # the throwaway tree tar is gone

    down = dk.DockerLocalBackend(exec_fn=FakeDocker(info_rc=1))
    res = down.preflight("orch-r2:local", tmp_dir=tmp_path)
    assert not res.ok and res.stage == dk.STAGE_DOCKER and "Cannot connect" in (res.detail_ko or "")

    no_image = dk.DockerLocalBackend(exec_fn=FakeDocker(image_rc=1))
    res = no_image.preflight("orch-r2:local", tmp_dir=tmp_path)
    assert not res.ok and res.stage == dk.STAGE_IMAGE and "orch-r2:local" in (res.detail_ko or "")

    broken = dk.DockerLocalBackend(exec_fn=FakeDocker())
    broken.run = _job_result("", infra="R2 컨테이너를 만들지 못했습니다")  # type: ignore[method-assign]
    res = broken.preflight("orch-r2:local", tmp_dir=tmp_path)
    assert not res.ok and res.stage == dk.STAGE_CONTAINER and res.image_id == IMAGE_ID

    no_tar = dk.DockerLocalBackend(exec_fn=FakeDocker())
    no_tar.run = _job_result("tar 0\ntimeout 1\nhead 1\npython3 0\npytest 0\n")  # type: ignore[method-assign]
    res = no_tar.preflight("orch-r2:local", tmp_dir=tmp_path)
    assert not res.ok and res.stage == dk.STAGE_TOOLS and "tar" in (res.detail_ko or "")

    js_only = dk.DockerLocalBackend(exec_fn=FakeDocker())
    js_only.run = _job_result("tar 1\ntimeout 1\nhead 1\npython3 0\npytest 0\n")  # type: ignore[method-assign]
    assert js_only.preflight("orch-r2:local", tmp_dir=tmp_path).ok  # runners are recorded, not required


def test_remote_preflight_reports_an_ssh_failure_as_the_ssh_step(tmp_path: Path) -> None:
    control = Path("/tmp") / f"orch-t-{tmp_path.name[-8:]}"
    b = RemoteDockerBackend("orch-mgr@vm.example", control_dir=control, exec_fn=FakeDocker(ssh_rc=255))
    try:
        res = b.preflight("orch-r2:v2", tmp_dir=tmp_path)
    finally:
        control.rmdir()
    assert not res.ok and res.stage == dk.STAGE_SSH
    assert r2places.missing_runner(f"{dk.EXE_MISSING_KO}: npx (r2_image 확인 필요)") == (True, "npx")
    assert r2places.missing_runner("ssh blip") == (False, None)


# --------------------------------------------------------------------------- manager fakes


class PreflightR2(LocalR2Backend):
    """LocalR2Backend with a readiness check the test steers (``result``)."""

    def __init__(self) -> None:
        super().__init__()
        self.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"tar": True, "python3": False})
        self.checks = 0
        self.fail_jobs: str | None = None
        self.kinds: list[str] = []

    def preflight(self, image: str, *, heads: Any = (), tmp_dir: Any = None) -> dk.Preflight:
        self.checks += 1
        return self.result

    def run(self, job: R2Job) -> R2Result:
        self.kinds.append(job.job_id)
        if self.fail_jobs is not None and not job.job_id.startswith("base-"):
            return R2Result(job_id=job.job_id, results=(), infra_error=self.fail_jobs)
        return super().run(job)


class FlakyPlace(LocalR2Backend):
    """No readiness check (a wrapper or a test fake): only the breaker applies."""

    def __init__(self) -> None:
        super().__init__()
        self.fail: str | None = None

    def run(self, job: R2Job) -> R2Result:
        if self.fail is not None:
            return R2Result(job_id=job.job_id, results=(), infra_error=self.fail)
        return super().run(job)


def _notices(m: Any, kind: NoticeKind) -> list[Any]:
    return [n for n in store.list_notices(m.conn) if n.kind is kind]


def test_no_paid_attempt_starts_before_the_place_passed_its_readiness_check(world: World) -> None:
    """DN-19/DN-32: the failing step is a setup to-do and the cards wait; once the place
    passes, an image without Python gets the built-in shadow lists and work starts."""
    r2 = PreflightR2()
    r2.result = dk.Preflight(ok=False, stage=dk.STAGE_IMAGE, detail_ko="R2 이미지(orch-r2:local)가 없습니다")
    m = world.start(r2_factory=lambda host: r2)
    _gid, ids = world.ready(m, "CH1")
    world.drive(m, lambda: bool(_notices(m, NoticeKind.R2_PREFLIGHT)), timeout=30)
    world.drive(m, lambda: "준비 확인 실패(image)" in m.waiting_reason.get(ids[0], ""), timeout=30)
    assert all(world.attempts(m, c) == [] for c in ids)
    assert [e["payload"]["ok"] for e in world.events(m, "r2_preflight")] == [False]
    lines = m.r2_preflight_lines()
    assert len(lines) == 1 and "준비 확인 실패(image)" in lines[0]

    r2.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"tar": True, "python3": False})
    world.drive(m, lambda: world.state(m, ids[0]) is not CardState.READY, timeout=60, step=61)
    assert not _notices(m, NoticeKind.R2_PREFLIGHT)
    img = store.get_r2_image(m.conn, IMAGE_ID)
    assert img is not None and img.shadow_names == prot.BUILTIN_SHADOW_NAMES and img.tools == r2.result.tools
    assert [e["payload"]["state"] for e in world.events(m, "r2_place")] == ["down", "up"]
    plan = m.r2_plan()
    assert plan is not None and plan.host_id == "docker_local" and plan.image_id == IMAGE_ID
    assert plan.shadow_names == prot.BUILTIN_SHADOW_NAMES


def test_the_shadow_names_are_measured_once_per_image_before_the_place_is_used(world: World) -> None:
    """DN-32: an image with Python and pytest runs the probe as one R2 job first."""
    r2 = PreflightR2()
    r2.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"python3": True, "pytest": True})
    probe_jobs: list[R2Job] = []

    def probe(job: R2Job) -> R2Result:
        probe_jobs.append(job)
        out = job.commands[0].junit_path
        assert job.commands[0].argv[2] == prot.SHADOW_PROBE_SCRIPT and job.commands[0].argv[4] == out
        cr = _cr((), _probe_out().encode())
        return R2Result(job_id=job.job_id, results=(cr,))

    real_run = r2.run
    r2.run = lambda job: probe(job) if job.job_id.startswith("shadow-") else real_run(job)  # type: ignore[method-assign]
    m = world.start(r2_factory=lambda host: r2)
    world.apply(m)
    world.drive(m, lambda: m.r2_plan() is not None, timeout=30)
    assert len(probe_jobs) == 1
    plan = m.r2_plan()
    assert plan is not None and plan.shadow_names is not None and "newshadow" in plan.shadow_names
    assert set(prot.BUILTIN_SHADOW_NAMES) <= set(plan.shadow_names)
    (ev,) = world.events(m, "r2_image_probe")
    assert ev["payload"]["names"] == len(plan.shadow_names)
    for _ in range(3):
        m.tick()
    assert len(probe_jobs) == 1  # measured once per image id


def test_two_cards_with_r2_problems_take_the_place_down_without_holds(world: World) -> None:
    """DN-21: the breaker opens at two distinct cards; no hold, no infra streak; the place
    comes back on the next due check and the cards' checks run again."""
    r2 = FlakyPlace()
    m = world.start(r2_factory=lambda host: r2)
    r2.fail = "ssh blip"
    _gid, ids = world.ready(m, "CH1", "CH2")
    world.drive(m, lambda: bool(_notices(m, NoticeKind.R2_PLACE_DOWN)), timeout=120)
    place = store.get_r2_place(m.conn, "docker_local")
    assert place is not None and place.down and len({c for c, _ in place.failures}) >= 2
    assert not world.events(m, "held")
    (down,) = world.events(m, "r2_place")
    assert down["level"] == "high" and down["payload"]["state"] == "down"
    waiting = [c for c in ids if "R2 장소(docker_local)를 지금 쓸 수 없어" in m.waiting_reason.get(c, "")]
    assert waiting
    r2.fail = None
    world.drive(m, lambda: all(world.state(m, c) is CardState.MERGED for c in ids), timeout=180, step=61)
    assert not _notices(m, NoticeKind.R2_PLACE_DOWN) and not world.events(m, "held")
    assert [e["payload"]["state"] for e in world.events(m, "r2_place")] == ["down", "up"]


def test_a_missing_test_executable_is_a_todo_not_retries(world: World) -> None:
    """DN-21: the image lacks the runner: the place is down at once with a setup to-do."""
    r2 = FlakyPlace()
    m = world.start(r2_factory=lambda host: r2)
    r2.fail = f"{dk.EXE_MISSING_KO}: pytest (r2_image 확인 필요)"
    _gid, ids = world.ready(m, "CH1")
    # Only the chore card is checked: with the e2e card too, both checks can end in the
    # same tick, before the place is down, and each card then has one failure.
    world.ok(m, "stop", {"scope": "card", "target": ids[-1]})
    world.drive(m, lambda: bool(_notices(m, NoticeKind.R2_EXE_MISSING)), timeout=120)
    (todo,) = _notices(m, NoticeKind.R2_EXE_MISSING)
    assert todo.kind.value.startswith("setup_") and "pytest" in todo.text_ko and todo.level == "high"
    fails = [e for e in world.events(m, "check_failed") if e["payload"].get("infra")]
    assert len(fails) == 1 and not world.events(m, "held")
    assert fails[0]["subjects"]["card"] == ids[0]
    assert store.get_r2_place(m.conn, "docker_local").down
    # The card waits for the place; no check retry is counted for it.
    assert "R2 장소(docker_local)를 지금 쓸 수 없어" in m.waiting_reason.get(ids[0], "")


def test_a_runner_only_one_card_needs_holds_that_card_and_keeps_the_place_up(world: World) -> None:
    """DN-21: an executable no repository's full_test uses (or a module ``-m`` loads) is
    the card's problem: held at once, no place down, no head the readiness check needs."""
    r2 = PreflightR2()
    m = world.start(r2_factory=lambda host: r2)
    _gid, ids = world.ready(m, "CH1")
    r2.fail_jobs = f"{dk.EXE_MISSING_KO}: npx (r2_image 확인 필요)"
    world.drive(m, lambda: world.state(m, ids[0]) is CardState.HELD, timeout=120)
    hold = store.card_hold(m.conn, ids[0])
    assert hold is not None and hold.kind.value == "card_problem" and "npx" in (hold.reason or "")
    assert not world.events(m, "r2_place") and not _notices(m, NoticeKind.R2_EXE_MISSING)
    place = store.get_r2_place(m.conn, "docker_local")
    assert place is None or not place.down
    assert m._r2_states()["docker_local"].heads == set() and m.r2_plan() is not None

    # A missing module (python3 without pytest) never brings the place down either.
    r2.fail_jobs = f"R2 이미지의 python3에 {dk.MODULE_MISSING_KO}: pytest (r2_image 확인 필요)"
    world.ok(m, "unhold", {"target": ids[0], "force": True, "note": "다시"}, verified=True)
    world.drive(m, lambda: world.state(m, ids[0]) is CardState.HELD, timeout=120)
    assert not world.events(m, "r2_place") and m.r2_plan() is not None


def test_a_clean_job_does_not_bring_up_a_place_its_readiness_check_took_down(world: World) -> None:
    """DN-21: a place with a readiness check comes up only through that check."""
    r2 = PreflightR2()
    m = world.start(r2_factory=lambda host: r2)
    world.apply(m)
    world.drive(m, lambda: m.r2_plan() is not None, timeout=30)
    st = m._r2_states()["docker_local"]
    st.heads.add("npx")
    r2.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"python3": False, "npx": False})
    st.recheck = True
    world.drive(m, lambda: m.r2_plan() is None, timeout=30)
    checks = r2.checks
    m.r2_job_ok("docker_local")  # an earlier job comes back clean
    assert store.get_r2_place(m.conn, "docker_local").down and st.recheck
    r2.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"python3": False, "npx": True})
    world.drive(m, lambda: m.r2_plan() is not None, timeout=30)
    assert r2.checks > checks


# --------------------------------------------------------------------------- DN-13, DN-40


def test_an_unchanged_merge_reuses_the_attempts_pass_and_the_size_is_stored(world: World) -> None:
    m = world.start()
    _gid, ids = world.ready(m, "CH1")
    world.drive(m, lambda: all(world.state(m, c) is CardState.MERGED for c in ids), timeout=180)
    for cid in ids:
        (att,) = world.attempts(m, cid)
        assert att.size_actual is not None  # DN-40: computed once at the check stage
    rows = m.conn.execute("SELECT purpose, outcome FROM check_results ORDER BY id").fetchall()
    purposes = [(r["purpose"], r["outcome"]) for r in rows]
    assert (CheckPurpose.ATTEMPT.value, CheckOutcome.PASS.value) in purposes
    reused = world.events(m, "recheck_reused")
    merges = {r["id"] for r in m.conn.execute("SELECT id FROM merges WHERE status = 'merged'")}
    rechecked = {j.job_id.split("-", 1)[0] for j in world.r2.jobs} & merges
    assert reused, purposes
    assert {e["subjects"]["merge"] for e in reused} | rechecked == merges
    assert not {e["subjects"]["merge"] for e in reused} & rechecked  # reused: no R2 run
    for e in reused:
        assert e["payload"]["from_attempt"].startswith("A")


def test_baselines_are_stored_and_loaded_back_after_a_restart(world: World) -> None:
    m = world.start()
    _gid, ids = world.ready(m, "CH1")  # no tick: nothing runs
    plan = m.r2_plan()
    assert plan is not None
    report = JUnitReport(
        format="junit",
        cases=(
            CaseResult(id="tests/test_a.py::test_a", status=CaseStatus.PASSED, message="secret-ish text"),
        ),
    )
    from orch.pipeline import Baseline

    repo = world.card(m, ids[0]).repo_id
    m.save_baselines(repo, {("t" * 40, DEFAULT_FULL_TEST): Baseline(report=report)}, plan)
    (row,) = m.conn.execute("SELECT * FROM check_results WHERE purpose = 'baseline'").fetchall()
    assert "secret-ish" not in row["report"] and row["outcome"] == "pass"
    m.save_baselines(repo, {("t" * 40, DEFAULT_FULL_TEST): Baseline(report=report)}, plan)  # once
    assert m.conn.execute("SELECT count(*) FROM check_results").fetchone()[0] == 1
    m.__dict__.pop("_saved_baseline_marks")
    cache: dict[Any, Any] = {}
    m.load_baseline(repo, cache, "t" * 40, DEFAULT_FULL_TEST, plan)
    (b,) = cache.values()
    assert b.report.cases[0].id == "tests/test_a.py::test_a" and b.report.cases[0].status is CaseStatus.PASSED
    other = r2places.place_parts(plan) | {"image_id": "sha256:other"}
    assert other != r2places.place_parts(plan)


def test_main_that_cannot_collect_blocks_new_attempts_of_its_repo(world: World) -> None:
    """DN-13: COLLECT_ERROR / NO_RUNNER block the repo with a to-do (the -p hint); a red
    main does not; a clean baseline clears the block."""
    m = world.start()
    _gid, ids = world.ready(m, "CH1")  # no tick: nothing runs
    plan = m.r2_plan()
    assert plan is not None
    repo = world.card(m, ids[0]).repo_id
    m.__dict__.setdefault("_baseline_running", set())
    crit = DEFAULT_FULL_TEST
    plan_cmd = CommandPlan(argv=("pytest", "-q"), junit_path="/out/x.xml")

    def runs(report: JUnitReport | None, exit_code: int = 2) -> JobRuns:
        run = CommandRun(
            criterion=crit, argv=plan_cmd.argv, exit_code=exit_code, timed_out=False, report=report
        )
        return JobRuns(job_id="base-x", runs=(run,))

    broken = JUnitReport(format="junit", cases=(), collection_errors=("tests/test_a.py",))
    m._on_baseline(repo, "a" * 40, crit, plan, runs(broken), None)
    why = m.r2_gate_ko(repo)
    assert why is not None and "-p" in why
    (todo,) = _notices(m, NoticeKind.BASELINE_BLOCKED)
    assert todo.target_id == repo and "tests/test_a.py" in todo.text_ko
    (ev,) = world.events(m, "baseline")
    assert ev["level"] == "warn" and ev["payload"]["outcome"] == "collect_error"

    m._on_baseline(repo, "b" * 40, crit, plan, runs(None, exit_code=127), None)
    assert "실행하지 못했습니다" in (m.r2_gate_ko(repo) or "")

    red = JUnitReport(format="junit", cases=(CaseResult(id="t::x", status=CaseStatus.FAILED),))
    m._on_baseline(repo, "c" * 40, crit, plan, runs(red, exit_code=1), None)
    assert m.r2_gate_ko(repo) is None and not _notices(m, NoticeKind.BASELINE_BLOCKED)
    assert ("c" * 40, crit) in m.baselines[repo]


# --------------------------------------------------------------------------- review fixes


def _ticks(world: World, m: Any, n: int, step: float) -> None:
    for _ in range(n):
        m.tick()
        world.clock.advance(step)
        time.sleep(0.01)


def test_a_failing_shadow_measurement_backs_off_and_leaves_the_breaker_alone(world: World) -> None:
    """DN-32: a measurement that always fails is tried SHADOW_PROBE_TRIES times with a
    growing wait, never flapping the place down and up; a policy apply tries again."""
    r2 = PreflightR2()
    r2.result = dk.Preflight(ok=True, image_id=IMAGE_ID, tools={"python3": True, "pytest": True})
    probes: list[str] = []
    real_run = r2.run

    def run(job: R2Job) -> R2Result:
        if job.job_id.startswith("shadow-"):
            probes.append(job.job_id)
            return R2Result(job_id=job.job_id, results=(), infra_error="mktemp failed")
        return real_run(job)

    r2.run = run  # type: ignore[method-assign]
    m = world.start(r2_factory=lambda host: r2)
    world.apply(m)
    _ticks(world, m, 150, 31.0)  # ~77 minutes of manager time
    assert len(probes) == r2places.SHADOW_PROBE_TRIES
    assert not world.events(m, "r2_place") and m.r2_plan() is None
    (todo,) = _notices(m, NoticeKind.R2_PLACE_DOWN)
    assert "mktemp failed" in todo.text_ko and "policy apply" in todo.text_ko
    assert "재지 못했습니다" in m.r2_wait_ko()
    fails = [e["payload"]["tries"] for e in world.events(m, "r2_image_probe")]
    assert fails == list(range(1, r2places.SHADOW_PROBE_TRIES + 1))
    world.apply(m)  # unchanged policy: still the person's "look again"
    world.drive(m, lambda: len(probes) > r2places.SHADOW_PROBE_TRIES, timeout=30, step=1.0)


class TimeoutBase(PreflightR2):
    """Main's full test always runs past the R2 limit."""

    def __init__(self) -> None:
        super().__init__()
        self.base_jobs = 0

    def run(self, job: R2Job) -> R2Result:
        if job.job_id.startswith("base-"):
            self.base_jobs += 1
            return R2Result(job_id=job.job_id, results=(), infra_error="R2 작업 시간 초과")
        return super().run(job)


def test_a_baseline_that_hits_r2_problems_is_run_again_with_a_growing_wait(world: World) -> None:
    """DN-13: not back to back for a repository with no cards at all."""
    r2 = TimeoutBase()
    m = world.start(r2_factory=lambda host: r2)
    world.apply(m)
    world.goal(m)
    _ticks(world, m, 200, 31.0)  # ~1.7 hours: 5, 10, 20, 40 minutes apart
    assert 3 <= r2.base_jobs <= 6


def _base_runs(report: JUnitReport | None, exit_code: int | None = 2, problem: str | None = None) -> JobRuns:
    run = CommandRun(
        criterion=DEFAULT_FULL_TEST,
        argv=("pytest", "-q"),
        exit_code=exit_code,
        timed_out=False,
        report=report,
        junit_problem_ko=problem,
    )
    return JobRuns(job_id="base-x", runs=(run,))


def test_a_killed_baseline_does_not_block_and_an_apply_measures_a_blocking_one_again(world: World) -> None:
    """DN-13: exit 137 (memory cap) before JUnit says nothing about collection; a stored
    collection error is measured again after a policy apply, as its to-do says."""
    r2 = PreflightR2()
    m = world.start(r2_factory=lambda host: r2)
    world.apply(m)
    world.goal(m)
    repo = store.list_repos(m.conn)[0].id
    world.drive(m, lambda: m.r2_plan() is not None, timeout=30)
    world.settle(m)  # Drain the initial baseline before injecting the two results below.
    plan = m.r2_plan()
    assert plan is not None
    canonical = m.canonical(repo)
    tree = canonical.tree_of(canonical.ref_value(MAIN_REF))
    m.baselines.clear()
    m.__dict__.setdefault("_baseline_running", set())
    killed = _base_runs(None, 137, "JUnit 파일이 만들어지지 않았습니다 (종료 코드 137: R2 메모리 상한)")
    m._on_baseline(repo, tree, DEFAULT_FULL_TEST, plan, killed, None)
    assert m.r2_gate_ko(repo) is None and not _notices(m, NoticeKind.BASELINE_BLOCKED)
    assert (
        m.conn.execute("SELECT count(*) FROM check_results WHERE outcome = 'collect_error'").fetchone()[0]
        == 0
    )

    broken = JUnitReport(format="junit", cases=(), collection_errors=("tests/test_a.py",))
    m._on_baseline(repo, tree, DEFAULT_FULL_TEST, plan, _base_runs(broken), None)
    assert m.r2_gate_ko(repo) is not None
    before = sum(1 for k in r2.kinds if k.startswith("base-"))
    world.apply(m)  # nothing changed in the control files
    world.drive(m, lambda: m.r2_gate_ko(repo) is None, timeout=60, step=61)
    assert sum(1 for k in r2.kinds if k.startswith("base-")) > before


def test_a_late_baseline_stays_with_the_place_it_ran_on(world: World) -> None:
    """DN-13: a job from before a place switch writes only into its own (detached) cache
    and stores only its own tree under its own place."""
    m = world.start()
    _gid, ids = world.ready(m, "CH1")
    new = m.r2_plan()
    assert new is not None
    old = dataclasses.replace(new, image_id="sha256:old")
    repo = world.card(m, ids[0]).repo_id
    m.__dict__.setdefault("_baseline_running", set())
    passed = JUnitReport(format="junit", cases=(CaseResult(id="t::y", status=CaseStatus.PASSED),))
    m.baselines[repo] = {("2" * 40, DEFAULT_FULL_TEST): Baseline(report=passed)}
    detached: dict[Any, Any] = {}
    red = JUnitReport(format="junit", cases=(CaseResult(id="t::x", status=CaseStatus.FAILED),))
    m._on_baseline(repo, "1" * 40, DEFAULT_FULL_TEST, old, _base_runs(red, 1), None, cache=detached)
    assert list(m.baselines[repo]) == [("2" * 40, DEFAULT_FULL_TEST)]
    assert ("1" * 40, DEFAULT_FULL_TEST) in detached
    rows = m.conn.execute("SELECT tree, config_key FROM check_results WHERE purpose = 'baseline'").fetchall()
    assert [(r["tree"], r["config_key"]) for r in rows] == [
        ("1" * 40, r2places._baseline_key(old, DEFAULT_FULL_TEST))
    ]


def test_the_baseline_to_do_goes_with_a_clean_baseline_after_a_restart(world: World) -> None:
    m = world.start()
    _gid, ids = world.ready(m, "CH1")
    plan = m.r2_plan()
    repo = world.card(m, ids[0]).repo_id
    m.__dict__.setdefault("_baseline_running", set())
    broken = JUnitReport(format="junit", cases=(), collection_errors=("tests/test_a.py",))
    m._on_baseline(repo, "a" * 40, DEFAULT_FULL_TEST, plan, _base_runs(broken), None)
    assert _notices(m, NoticeKind.BASELINE_BLOCKED)
    m.__dict__.pop("_baseline_blocked")  # what a restart forgets; the notice row stays
    ok = JUnitReport(format="junit", cases=(CaseResult(id="t::x", status=CaseStatus.PASSED),))
    m._on_baseline(repo, "b" * 40, DEFAULT_FULL_TEST, plan, _base_runs(ok, 0), None)
    assert m.r2_gate_ko(repo) is None and not _notices(m, NoticeKind.BASELINE_BLOCKED)


def test_a_host_that_left_the_config_takes_its_down_state_and_to_dos_along(world: World) -> None:
    m = world.start()
    world.apply(m)
    now = world.clock()
    store.set_r2_down(m.conn, "docker_local", "R2 이미지에 pytest 없음", next_probe_at=now + 60, now=now)
    for kind in (NoticeKind.R2_PLACE_DOWN, NoticeKind.R2_EXE_MISSING):
        store.set_notice(m.conn, store.notice_key(kind, "docker_local"), kind=kind, text_ko="x", level="high")
    h = world.paths.control_file("hosts.toml")
    text = h.read_text(encoding="utf-8")
    on = 'kind = "docker_local"\nenabled = true'
    assert on in text
    h.write_text(text.replace(on, 'kind = "docker_local"\nenabled = false'), encoding="utf-8")
    world.apply(m)
    _ticks(world, m, 2, 1.0)
    assert not _notices(m, NoticeKind.R2_PLACE_DOWN) and not _notices(m, NoticeKind.R2_EXE_MISSING)
    assert not store.get_r2_place(m.conn, "docker_local").down


def test_a_check_result_key_names_the_check_rules_version(world: World) -> None:
    """DN-13: a PASS stored under older check rules is never reused at a merge."""
    m = world.start()
    _gid, ids = world.ready(m, "CH1")
    plan = m.r2_plan()
    assert plan is not None
    card = world.card(m, ids[0])
    kw: dict[str, Any] = dict(
        phase="merge", base_tree="t" * 40, pin=None, full_test=None, acc_paths=(), goal_ids=(), r2=plan
    )
    key = r2places.check_key(card, **kw)
    base = r2places._baseline_key(plan, DEFAULT_FULL_TEST)
    old = r2places.CHECK_RULES_VERSION
    try:
        r2places.CHECK_RULES_VERSION = old + 1
        assert r2places.check_key(card, **kw) != key
        assert r2places._baseline_key(plan, DEFAULT_FULL_TEST) != base
    finally:
        r2places.CHECK_RULES_VERSION = old
