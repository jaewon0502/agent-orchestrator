"""Review round 2, sched cluster: manager tests (S7, S10, S11, S12, S21, S33)."""

from __future__ import annotations

import dataclasses
import errno
import os
import sys
import threading
from pathlib import Path
from typing import Any

import pytest

import orch.manager.schedule as sched
from orch import creds, proc
from orch.classify import Classification
from orch.manager.repos import kv_handoff
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from r2_local import LocalR2Backend
from test_manager_fakes import CALC_WITH_MUL, FAIL_OUT, PASS_OUT, World, crit, e2e, sh_git
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


VM1 = """
[hosts.vm1]
kind = "docker_remote"
enabled = true
ssh_target = "orch-mgr@vm.example"
r2_image = "orch-r2:v2"
"""


def _switch_to_vm1(world: World) -> None:
    h = world.paths.control_file("hosts.toml")
    text = h.read_text(encoding="utf-8").replace(
        'kind = "docker_local"\nenabled = true', 'kind = "docker_local"\nenabled = false'
    )
    h.write_text(text + VM1, encoding="utf-8")


# --------------------------------------------------------------------------- S7


def test_full_test_baselines_are_dropped_when_the_r2_place_changes(world):
    """S7: a baseline measured on one R2 place is never compared with a candidate run
    on another (a host switch, or a new r2_image on the same host)."""
    new = LocalR2Backend()
    m = world.start(r2_factory=lambda host: new if host.id == "vm1" else world.r2)
    world.apply(m)
    assert m.r2_plan() is not None
    m.baselines["R1"] = {"k": object()}
    assert m.r2_plan() is not None and "R1" in m.baselines  # same place: kept
    world.apply(m)  # an apply that changes nothing about R2
    assert m.r2_plan() is not None and "R1" in m.baselines
    _switch_to_vm1(world)
    world.apply(m)
    plan = m.r2_plan()
    assert plan is not None and plan.backend is new and plan.image == "orch-r2:v2"
    assert not m.baselines
    m.baselines["R1"] = {"k": object()}
    h = world.paths.control_file("hosts.toml")
    h.write_text(h.read_text(encoding="utf-8").replace("orch-r2:v2", "orch-r2:v3"), encoding="utf-8")
    world.apply(m)
    plan = m.r2_plan()
    assert plan is not None and plan.image == "orch-r2:v3" and not m.baselines


PLACE_TEST = (
    "import os\n\n\ndef test_place():\n"
    "    assert os.environ.get('ORCH_PLACE') == 'new'\n"
    "    assert not os.path.exists('notes/CH1/break.txt')\n"
)


def test_a_stale_baseline_from_the_old_place_does_not_hide_a_regression(world):
    """S7: test_place fails everywhere on the old place, so its base run there says
    'failed before'. On the new place the base passes and the candidate breaks it:
    that must be a full-test regression, and nothing reaches main."""
    (world.source / "tests" / "test_place.py").write_text(PLACE_TEST, encoding="utf-8")
    sh_git(world.source, "add", "-A")
    sh_git(world.source, "commit", "-qm", "place")
    old = LocalR2Backend(job_env=lambda job: {"ORCH_PLACE": "old"})
    new = LocalR2Backend(job_env=lambda job: {"ORCH_PLACE": "new"})
    m = world.start(r2_factory=lambda host: new if host.id == "vm1" else old)
    world.judge.verdicts["문서 CH1"] = [FAIL_OUT, PASS_OUT]
    files = {"notes/CH1/a.txt": "work\n", "notes/CH1/break.txt": "x\n"}
    f2 = {**files, "notes/CH1/v.txt": "2\n"}
    _, ids = world.ready(
        m, "CH1", behave={"C00001": [{"do": "done", "files": files}, {"do": "done", "files": f2}]}
    )
    c1 = ids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 2, timeout=120)
    _switch_to_vm1(world)
    world.apply(m)
    world.drive(
        m,
        lambda: (
            world.state(m, c1) in (CardState.MERGED, CardState.HELD)
            or len(world.events(m, "check_failed")) >= 1
        ),
        timeout=240,
    )
    world.settle(m)
    fails = world.events(m, "check_failed")
    assert fails and fails[0]["payload"]["stage"] == "full_test" and fails[0]["payload"]["infra"] is False
    assert "notes/CH1/break.txt" not in world.main_files(m)
    assert new.jobs, "the second check ran on the new place"


# --------------------------------------------------------------------------- S10

MUL_TEST_DATA = (
    "import json\nfrom pathlib import Path\n\n"
    "CASES = Path(__file__).resolve().parent.parent / 'helpers' / 'cases.json'\n\n\n"
    "def test_mul():\n    from calc import mul\n\n"
    "    for a, b, want in json.loads(CASES.read_text()):\n        assert mul(a, b) == want\n\n\n"
    "def test_mul_zero():\n    from calc import mul\n\n    assert mul(5, 0) == 0\n"
)
E2E_BODY = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 2) == 4\n"


def helper_cards() -> list[dict[str, Any]]:
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "수락 테스트",
            "instructions": "tests/acceptance 아래에 테스트와 공용 데이터",
            "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/helpers/**"],
            "acceptance": {"paths": ["tests/acceptance/helpers/**"]},
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul 구현",
            "instructions": "calc.py에 mul을 더한다",
            "owns_paths": ["calc.py"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/a/**"],
                "test_ids": ["test_mul", "test_mul_zero"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance/a", "-q", tests_min=2)],
        },
        e2e(E2E_BODY),
    ]


def test_a_build_starts_and_is_checked_with_the_test_cards_own_files(world):
    """S10: files pinned under the test card's own acceptance.paths (case data its tests
    read) are in the build card's start tree and checks, so its acceptance passes."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    helper = "tests/acceptance/helpers/cases.json"
    world.behave(
        {
            "C00001": [
                {
                    "do": "done",
                    "files": {
                        "tests/acceptance/a/test_mul.py": MUL_TEST_DATA,
                        helper: "[[2, 3, 6], [4, 4, 16]]\n",
                    },
                }
            ],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E_BODY}}],
        }
    )
    _t1, b1, _e = world.add_cards(m, gid, helper_cards())
    passed = (CardState.JUDGING, CardState.QUEUED, CardState.MERGING, CardState.MERGED)
    world.drive(
        m,
        lambda: world.state(m, b1) in (*passed, CardState.HELD) or len(world.attempts(m, b1)) >= 2,
        timeout=240,
    )
    atts = world.attempts(m, b1)
    assert len(atts) == 1 and world.state(m, b1) in passed, world.describe(m)
    assert helper in m.canonical("R1").ls_tree(atts[0].start_tree)
    assert not [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == b1]


# --------------------------------------------------------------------------- S11


def _stop_with_work(world: World, m: Any, cid: str) -> str:
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    aid = next(a for a, ra in m.running.items() if ra.card_id == cid)
    world.drive(m, lambda: world.attempts_by(cid) >= 1, timeout=30, step=0)
    wt = world.paths.worktree(aid)
    (wt / "notes" / "K1").mkdir(parents=True, exist_ok=True)
    (wt / "notes" / "K1" / "a.txt").write_text("half done\n", encoding="utf-8")
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: world.state(m, cid) is CardState.STOPPED, timeout=30, step=0)
    assert store.kv_get(m.conn, sched.kv_resume(cid)) is not None
    head = (store.kv_get(m.conn, kv_handoff(cid)) or {}).get("head_sha")
    assert head
    return head


SLEEP_THEN_B = [{"do": "sleep", "s": 60}, {"do": "done", "files": {"notes/K1/b.txt": "b\n"}}]


def test_a_setup_failure_right_after_resume_keeps_the_stopped_work(world, monkeypatch):
    """S11: the seed is used up only by an attempt with a final snapshot of its own;
    a keychain failure of the first attempt after the resume keeps it."""
    m = world.start()
    _, cids = world.ready(m, "K1", behave={"C00001": SLEEP_THEN_B})
    cid = cids[0]
    _stop_with_work(world, m, cid)
    calls = [0]
    real = world.creds.read

    def read(account):
        calls[0] += 1
        if calls[0] == 1:  # the keychain is locked once, right after the resume
            raise creds.CredentialReadError("키체인을 읽지 못했습니다 (security 종료 코드 36)")
        return real(account)

    monkeypatch.setattr(world.creds, "read", read)
    world.ok(m, "resume", {"scope": "card", "target": cid}, verified=True)
    world.drive(
        m, lambda: len(world.attempts(m, cid)) >= 3 and world.attempts(m, cid)[2].ended_at, timeout=90
    )
    a2, a3 = world.attempts(m, cid)[1:3]
    assert a2.outcome is Outcome.TRANSIENT and a3.result_tree
    files = set(m.canonical("R1").ls_tree(a3.result_tree))
    assert {"notes/K1/a.txt", "notes/K1/b.txt"} <= files
    assert store.kv_get(m.conn, sched.kv_resume(cid)) is None  # used up by A3's snapshot


def test_a_stop_before_spawn_of_the_resumed_attempt_keeps_seed_and_head(world, monkeypatch):
    """S11: stopped again before its CLI starts, the resumed attempt keeps the seed and
    the handoff still names the first snapshot."""
    m = world.start()
    _, cids = world.ready(m, "K1", behave={"C00001": SLEEP_THEN_B})
    cid = cids[0]
    head = _stop_with_work(world, m, cid)
    seed = store.kv_get(m.conn, sched.kv_resume(cid))
    real = sched.run_attempt
    entered = threading.Event()

    def slow_setup(plan_, **kw):
        entered.set()
        kw["stop_event"].wait(20)  # setup takes a moment; the stop arrives meanwhile
        return real(plan_, **kw)

    monkeypatch.setattr(sched, "run_attempt", slow_setup)
    world.ok(m, "resume", {"scope": "card", "target": cid}, verified=True)
    world.drive(m, entered.is_set, timeout=60)
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: world.state(m, cid) is CardState.STOPPED, timeout=60, step=0)
    assert len(world.attempts(m, cid)) == 2
    assert store.kv_get(m.conn, sched.kv_resume(cid)) == seed
    assert (store.kv_get(m.conn, kv_handoff(cid)) or {}).get("head_sha") == head


# --------------------------------------------------------------------------- S12


def test_one_eagain_on_spawn_turns_no_offering_off(world, monkeypatch):
    """S12: a failed fork is transient: not counted, retried, nothing disabled."""
    real = proc.spawn
    calls = [0]

    def flaky(launch, **kw):
        calls[0] += 1
        if calls[0] == 1:
            raise BlockingIOError(errno.EAGAIN, "Resource temporarily unavailable")
        return real(launch, **kw)

    monkeypatch.setattr(proc, "spawn", flaky)
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 1 and world.attempts(m, c1)[0].ended_at, timeout=60)
    a1 = world.attempts(m, c1)[0]
    assert a1.outcome is Outcome.TRANSIENT and not a1.counts_as_failure
    assert not [o.offering.id for o in store.list_offerings(m.conn) if o.disabled]
    world.drive(m, lambda: world.state(m, c1) in (CardState.MERGED, CardState.HELD), timeout=120)
    assert world.state(m, c1) is CardState.MERGED, world.describe(m)


# --------------------------------------------------------------------------- S21


def test_a_disable_from_a_run_older_than_the_offering_row_is_skipped(world):
    """S21: DisableOffering applies only to the offering the run was launched with."""
    m = world.start()
    world.apply(m)
    st = store.list_offerings(m.conn)[0]
    oid, launched = st.offering.id, st.offering
    cls = Classification(outcome=Outcome.MODEL_UNAVAILABLE, reason="no model", counts_as_failure=False)
    world.clock.advance(5.0)
    now = m.now()
    # Launched with the model an alias fix has since replaced.
    with m.conn:
        m.apply_router_actions(dataclasses.replace(launched, model="bad-model"), cls, None, started_at=now)
    assert not store.get_offering(m.conn, oid).disabled
    # Launched before the offering was applied (or enabled) again.
    with m.conn:
        m.apply_router_actions(launched, cls, None, started_at=now - 60.0)
    assert not store.get_offering(m.conn, oid).disabled
    # A run on the current row still turns it off.
    with m.conn:
        m.apply_router_actions(launched, cls, None, started_at=now)
    st = store.get_offering(m.conn, oid)
    assert st.disabled and "model_unavailable" in (st.disabled_reason or "")


WRAP = r"""#!{py} -IS
import json, os, re, sys, time
argv = sys.argv[1:]
model = argv[argv.index("--model") + 1] if "--model" in argv else ""
if model != "bad-model":
    os.execv({orig!r}, [{orig!r}] + argv)
m = re.search(r"작업 카드 (C\d{{5}})", " ".join(argv))
card = m.group(1) if m else "unknown"
open(os.path.join({gates!r}, card + ".started"), "w").close()
init = {{"type": "system", "subtype": "init", "session_id": "s1", "apiKeySource": "none",
        "claude_code_version": "2.1.336", "cwd": os.getcwd(), "tools": {tools!r},
        "mcp_servers": [], "model": model, "permissionMode": "acceptEdits", "slash_commands": []}}
sys.stdout.write(json.dumps(init) + "\n"); sys.stdout.flush()
while not os.path.exists(os.path.join({gates!r}, card)):
    time.sleep(0.05)
sys.stderr.write("There's an issue with the selected model (bad-model). ")
sys.stderr.write("It may not exist or you may not have access to it.\n")
sys.stderr.flush()
sys.exit(1)
"""


def test_a_stale_attempt_does_not_turn_a_fixed_offering_off_again(world, tmp_path):
    """S21: the alias is fixed, applied and the offering enabled while a second attempt
    still runs the old model; its model_unavailable leaves the fixed offering on."""
    from orch.adapters.claude import R1_TOOLS

    oid = "claude.claude_plan.alt_tier.medium"
    gates = tmp_path / "gates"
    gates.mkdir()
    orig = world.bin / "claude.orig"
    os.rename(world.bin / "claude", orig)
    tools = [*R1_TOOLS, "StructuredOutput"]
    (world.bin / "claude").write_text(
        WRAP.format(py=sys.executable, orig=str(orig), gates=str(gates), tools=tools), encoding="utf-8"
    )
    os.chmod(world.bin / "claude", 0o700)
    a = world.paths.control_file("aliases.toml")
    a.write_text(a.read_text(encoding="utf-8").replace('model = "sonnet"', 'model = "bad-model"'), "utf-8")
    m = world.start()
    _, ids = world.ready(m, "CH1", "CH2")
    c1, c2 = ids[0], ids[1]
    world.drive(
        m, lambda: (gates / f"{c1}.started").exists() and (gates / f"{c2}.started").exists(), timeout=60
    )
    (gates / c1).touch()
    world.drive(m, lambda: store.get_offering(m.conn, oid).disabled, timeout=60, step=0.0)
    a.write_text(a.read_text(encoding="utf-8").replace('model = "bad-model"', 'model = "sonnet"'), "utf-8")
    world.apply(m)
    world.ok(m, "offering_enable", {"offering_id": oid})
    (gates / c2).touch()
    world.drive(m, lambda: not m.running, timeout=60, step=0.0)
    m.tick()
    st = store.get_offering(m.conn, oid)
    assert not st.disabled and st.offering.model == "sonnet"


# --------------------------------------------------------------------------- S33

NO_IMAGE_DOCKER = """#!/bin/sh
case "$1" in
  create) echo "Error response from daemon: No such image: orch-r2:local" >&2; exit 1;;
  *) exit 0;;
esac
"""


def test_a_broken_r2_place_starts_no_paid_run_and_holds_nothing(world):
    """S33, now DN-19/DN-21: the free readiness check finds the image missing before any
    paid attempt; the cards wait with the reason (no worker run, no check, no hold), the
    place is down with a backoff and one setup to-do names the failing step."""
    from orch.model import NoticeKind
    from orch.runners.docker import DockerLocalBackend

    docker = world.root / "docker-no-image"
    docker.write_text(NO_IMAGE_DOCKER, encoding="utf-8")
    docker.chmod(0o700)
    m = world.start(r2_factory=lambda host: DockerLocalBackend(docker=(str(docker),)))
    _, ids = world.ready(m, "CH1")
    world.drive(
        m, lambda: all("준비 확인 실패(image)" in m.waiting_reason.get(c, "") for c in ids), timeout=60
    )

    def probed_again() -> bool:
        place = store.get_r2_place(m.conn, "docker_local")
        return place is not None and place.probe_n >= 1

    world.drive(m, probed_again, timeout=60, step=61)  # checked again with a backoff
    for cid in ids:
        assert world.state(m, cid) is CardState.READY
        assert world.attempts(m, cid) == [] and world.attempts_by(cid) == 0
    assert not world.events(m, "check_failed") and not world.events(m, "held")
    place = store.get_r2_place(m.conn, "docker_local")
    assert place is not None and place.down and place.preflight_stage is not None
    (notice,) = [n for n in store.list_notices(m.conn) if n.kind is NoticeKind.R2_PREFLIGHT]
    assert "orch-r2:local" in notice.text_ko and notice.level == "high"
    assert [e["payload"]["state"] for e in world.events(m, "r2_place")] == ["down"]
