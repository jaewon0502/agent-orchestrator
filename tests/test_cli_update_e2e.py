"""End to end: a vendor CLI update never stops orch (§4.7, owner goal 2026-12-08).

A real ``PinnedExe`` over a real ``orch.cliver`` store, fake claude builds on a private
PATH and the fake World of tests/test_manager_fakes.py. Each build answers ``--version``
and ``--help`` like claude 2.1.337 (only the version differs) and otherwise runs the fake
CLI, or misbehaves on purpose: ``drift`` refuses orch's argv before its init event (a
harness_drift that points at the version), ``glitch`` crashes at start while a flag file
exists (a harness_drift the Mac may cause: no init event), ``upgrade`` says the vendor wants
a newer version first (P0-CONFIRM wording).
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from orch import cliver
from orch.adapters import claude as claude_mod
from orch.manager import __main__ as main_mod
from orch.manager import core as core_mod
from orch.manager.repos import kv_infra
from orch.manager.schedule import CLI_UPGRADE_KO
from orch.model import CardState, GoalState
from orch.proc import RunResult
from orch.store import repo as store
from orch.types import Outcome
from test_manager_admission import ONE_ROUTE
from test_manager_fakes import JudgeFake, World, chore, crit
from test_owner_manager import about, offerings_of, todo

CAP = claude_mod.CAPABILITY
FIXTURES = Path(__file__).resolve().parent / "fixtures"
UPGRADE_LINE = "Claude Code {v} is no longer supported. Please update to continue."
#: The updater's leftover of the previous build (agy 1.5.25 named it like this, 2026-12-07).
OLD_NAME = "claude.1796614029660099000.old"
#: Set in the environment of a judge's look at the build it launches: the build answers
#: as it answers orch's launch, and stops there (it runs no fake CLI after).
JUDGE_LOOK = "ORCH_TEST_JUDGE_LOOK"
SECOND_E2E = "from pathlib import Path\n\n\ndef test_flow2():\n    assert Path('notes/CH2/a.txt').exists()\n"

SCRIPT = """#!{python} -IS
import os, sys
args = sys.argv[1:]
if args == ["--version"]:
    print("{v} (Claude Code)")
    raise SystemExit(0)
if args and args[-1] == "--help":
    with open({help!r}, encoding="utf-8") as f:
        sys.stdout.write(f.read())
    raise SystemExit(0)
if {mode!r} == "drift":
    sys.stderr.write("error: unknown option '--strict-mcp-config'\\n")
    raise SystemExit(1)
if {mode!r} == "glitch" and os.path.exists({flag!r}):
    sys.stderr.write("Error: EMFILE: too many open files\\n")
    raise SystemExit(1)
if {mode!r} == "upgrade":
    sys.stderr.write({line!r} + "\\n")
    raise SystemExit(1)
if os.environ.get({look!r}) == "1":
    raise SystemExit(0)
os.execv({launcher!r}, [{launcher!r}, *args])
"""


class BuildJudge(JudgeFake):
    """The world's judge fake, but a claude judge first launches the pinned build with its
    argv: a build the vendor broke refuses its judge as it refuses the workers.

    The plain fake runs no CLI, so a judge on such a build looks like a run that works, and
    one that ends after the build was stopped clears the stop (``note_attempt``). Only for
    a build that is broken for every launch: a refusal one card's worker causes leaves its
    judges working (``test_one_card_alone_cannot_reject_a_tested_version``)."""

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        if adapter.harness == "claude":
            look = subprocess.run(
                list(launch.argv),
                env={**os.environ, JUDGE_LOOK: "1"},
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if look.returncode != 0:
                # proc.run turns the stderr into events too: the refusal is classified as
                # it is for a worker (cli_refused_launch, a version signal).
                return RunResult(
                    exit_code=look.returncode,
                    events=list(adapter.parse_stderr(look.stderr)),
                    stderr_tail=look.stderr,
                    pid=4242,
                    pgid=4242,
                )
        return super().__call__(launch, adapter, **kw)


class Rig:
    def __init__(self, world: World, tmp: Path) -> None:
        self.world = world
        self.pathbin = tmp / "path-bin"
        self.pathbin.mkdir()
        lines = (FIXTURES / "claude" / "recorded_help_2.1.337.txt").read_text("utf-8").splitlines(True)
        self.help = tmp / "claude-help.txt"
        self.help.write_text("".join(lines[1:]), "utf-8")
        self.store = cliver.CliVersions.for_paths(
            world.paths, env_path=f"{self.pathbin}{os.pathsep}/usr/bin{os.pathsep}/bin"
        )
        self.pins = main_mod.PinnedExe(self.store, ("claude",))

    def build(self, v: str, mode: str = "ok", *, name: str = "claude", flag: Path | None = None) -> Path:
        """A claude build of version ``v`` at ``path-bin/<name>``, swapped in atomically."""
        path = self.pathbin / name
        tmp = path.with_name(f".{name}.new")
        tmp.write_text(
            SCRIPT.format(
                python=sys.executable,
                v=v,
                help=str(self.help),
                mode=mode,
                line=UPGRADE_LINE.format(v=v),
                flag=str(flag or self.pathbin / "no-flag"),
                launcher=str(self.world.bin / "claude"),
                look=JUDGE_LOOK,
            ),
            "utf-8",
        )
        tmp.chmod(0o755)
        os.replace(tmp, path)
        return path

    def exe_for(self, harness: str) -> str:
        return self.pins(harness) if harness == "claude" else str(self.world.bin / harness)

    def start(self) -> Any:
        m = self.world.start(exe_for=self.exe_for, cli=self.pins)
        self.world.write_routes(ONE_ROUTE)  # chores run on claude, the e2e card on agy
        self.world.settle(m)  # the follow-up at start
        return m


@pytest.fixture
def rig(tmp_path: Path):
    w = World(tmp_path / "w")
    yield Rig(w, tmp_path)
    w.close()


def claude_off(m: Any) -> dict[str, str | None]:
    return {st.offering.id: st.disabled_reason for st in offerings_of(m, "claude") if st.disabled}


def goal_done(w: World, m: Any, gid: str, *, timeout: float = 120.0) -> None:
    w.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=timeout)
    w.settle(m)


def second_goal_cards() -> list[dict[str, Any]]:
    """A chore and its own end-to-end card (C00003, C00004), after a first goal: the test
    file has its own module name (pytest collects both e2e files on main)."""
    cards = [
        chore("CH2"),
        {
            "slug": "E2E2",
            "kind": "test",
            "end_to_end": True,
            "title": "종단 수락 2",
            "instructions": "tests/e2e2/test_flow2.py를 쓴다",
            "owns_paths": ["tests/e2e2/**"],
            "acceptance": {"paths": ["tests/e2e2/**"], "test_ids": ["test_flow2"]},
            "done_criteria": [crit("pytest", "tests/e2e2", "-q", tests_min=1)],
        },
    ]
    return cards


def todo_kinds(w: World, m: Any) -> list[str]:
    return [t.kind for t in todo(w, m)]


def test_a_same_flag_update_is_followed_and_passes_probation(rig: Rig) -> None:
    w = rig.world
    rig.build("2.1.337")
    assert rig.store.ensure_pinned(CAP).ok
    rig.build("2.1.338")  # same flags: followed by the free checks
    m = rig.start()
    (ev,) = about(w, m, core_mod.KIND_CLI_VERSION, "cli_version")
    assert ev["payload"]["action"] == "promoted" and ev["payload"]["to_version"] == "2.1.338"
    assert ev["payload"]["how"] == cliver.HOW_AUTO
    gid, cards = w.ready(m, "CH1", "CH2", "CH3")
    goal_done(w, m, gid, timeout=180)
    assert all(w.state(m, c) is CardState.MERGED for c in cards)
    summ = rig.store.summary("claude")
    assert (summ["current"], summ["previous"], summ["how"]) == ("2.1.338", "2.1.337", cliver.HOW_AUTO)
    assert summ["attempts"] == cliver.PROBATION_ATTEMPTS and summ["probation"] is False
    assert not about(w, m, core_mod.KIND_CLI_VERSION, "cli_rollback")


def test_a_drifting_update_rolls_back_and_the_card_still_merges(rig: Rig) -> None:
    """The run on the new version drifts: orch goes back to the previous copy, the card
    goes back to READY (harness_drift is not a strike, nothing is held) and merges on the
    previous version. One event says so; nothing is left off."""
    w = rig.world
    rig.build("2.1.337")
    assert rig.store.ensure_pinned(CAP).ok
    rig.build("2.1.338", "drift")
    m = rig.start()
    gid, (cid, eid) = w.ready(m, "CH1")
    goal_done(w, m, gid)
    atts = w.attempts(m, cid)
    assert atts[0].outcome is Outcome.HARNESS_DRIFT and not atts[0].counts_as_failure
    assert atts[-1].outcome is Outcome.SUCCEEDED
    assert w.state(m, cid) is CardState.MERGED and w.card(m, cid).hold_reason is None
    (rb,) = about(w, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert rb["level"] == "warn" and rb["payload"]["to_version"] == "2.1.337"
    assert claude_off(m) == {}
    st = rig.store.state("claude")
    assert st["current"] == "2.1.337" and st["versions"]["2.1.338"]["rejected"]
    assert "cli_stopped" not in todo_kinds(w, m)


def test_the_cli_on_path_deleted_keeps_running(rig: Rig) -> None:
    w = rig.world
    rig.build("2.1.337")
    assert rig.store.ensure_pinned(CAP).ok
    m = rig.start()
    (rig.pathbin / "claude").unlink()  # the person uninstalled it, or an updater is mid-swap
    w.clock.advance(core_mod.CLI_FOLLOW_EVERY_S + 1)
    w.settle(m)
    gid, (cid, _eid) = w.ready(m, "CH1")
    goal_done(w, m, gid)
    assert [a.outcome for a in w.attempts(m, cid)] == [Outcome.SUCCEEDED]
    assert claude_off(m) == {} and rig.store.current("claude") == "2.1.337"
    assert "cli_refused" not in todo_kinds(w, m)


def test_nothing_pinned_with_a_tested_build_the_updater_left_runs(rig: Rig) -> None:
    """A first start after the vendor already updated past the tested range: the tested
    build the updater kept is found and pinned, and the PATH version is followed against it."""
    w = rig.world
    rig.build("2.1.338")
    rig.build("2.1.337", name=OLD_NAME)
    m = rig.start()
    st = rig.store.state("claude")
    assert (st["current"], st["previous"]) == ("2.1.338", "2.1.337")
    assert st["versions"]["2.1.338"]["baseline"] == "2.1.337"
    gid, (cid, _eid) = w.ready(m, "CH1")
    goal_done(w, m, gid)
    assert w.state(m, cid) is CardState.MERGED and claude_off(m) == {}
    assert "cli_refused" not in todo_kinds(w, m)


def test_nothing_pinned_and_only_an_untested_version_runs_on_probation(rig: Rig) -> None:
    """P1a-DEFAULT, owner decision 2026-12-08: no tested build anywhere; the version on PATH
    runs on probation (required flags checked) instead of the harness staying off."""
    w = rig.world
    rig.build("2.1.338")
    m = rig.start()
    summ = rig.store.summary("claude")
    assert (summ["current"], summ["how"], summ["baseline"]) == ("2.1.338", cliver.HOW_AUTO, None)
    gid, (cid, _eid) = w.ready(m, "CH1")
    goal_done(w, m, gid)
    assert w.state(m, cid) is CardState.MERGED and claude_off(m) == {}
    assert rig.store.summary("claude")["attempts"] >= 1  # the chore (a judge run may count too)
    assert "cli_refused" not in todo_kinds(w, m)


def test_a_rejected_version_accepted_by_the_owner_is_used(rig: Rig) -> None:
    """2.1.338 drifted once and was rejected. The person checks the fixed build with the
    paid checks (``orch-p0 cli accept``; here the store calls it makes after they pass):
    the next runs use it and the '지금 할 일' item about it goes."""
    w = rig.world
    rig.build("2.1.337")
    assert rig.store.ensure_pinned(CAP).ok
    rig.build("2.1.338", "drift")
    m = rig.start()
    gid, (cid, _eid) = w.ready(m, "CH1")
    w.behave(
        {
            **json.loads(w.behave_file.read_text("utf-8")),
            "C00003": [{"do": "done", "files": {"notes/CH2/a.txt": "work\n"}}],
            "C00004": [{"do": "done", "files": {"tests/e2e2/test_flow2.py": SECOND_E2E}}],
        }
    )
    goal_done(w, m, gid)
    assert rig.store.state("claude")["versions"]["2.1.338"]["rejected"]
    w.clock.advance(core_mod.CLI_FOLLOW_EVERY_S + 1)
    w.settle(m)
    assert "cli_refused" in todo_kinds(w, m)  # the rejected version on PATH is not followed

    fixed = rig.build("2.1.338")  # the vendor's fixed build of the same version
    with rig.store.candidate(CAP, str(fixed)) as cand:
        assert cand.ok and cand.version == "2.1.338"
        p = rig.store.accept(CAP, cand, evidence={"run_id": "accept-claude-2.1.338-test", "checks": {}})
    assert p.ok and (p.version, p.how) == ("2.1.338", cliver.HOW_OWNER)
    assert "2.1.338" in rig.store.allowed_versions("claude")
    w.clock.advance(core_mod.CLI_FOLLOW_EVERY_S + 1)
    w.settle(m)
    assert "cli_refused" not in todo_kinds(w, m)
    runs_before = rig.store.summary("claude")["attempts"]
    gid2 = w.goal(m, "notes를 더 쓴다")
    cid2 = w.add_cards(m, gid2, second_goal_cards())[0]
    goal_done(w, m, gid2)
    assert w.state(m, cid2) is CardState.MERGED
    assert [a.outcome for a in w.attempts(m, cid2)] == [Outcome.SUCCEEDED]
    assert rig.store.current("claude") == "2.1.338"
    assert rig.store.summary("claude")["attempts"] == runs_before  # accepted: not on probation
    assert rig.store.state("claude")["versions"]["2.1.338"]["accepted"]["run_id"].startswith("accept-")


def test_a_vendor_forced_update_turns_only_that_cli_off_until_a_newer_one_is_followed(rig: Rig) -> None:
    w = rig.world
    rig.build("2.1.337", "upgrade")
    assert rig.store.ensure_pinned(CAP).ok
    m = rig.start()
    gid, (cid, _eid) = w.ready(m, "CH1")
    w.drive(m, lambda: bool(claude_off(m)) and not m.running, timeout=90)
    w.settle(m)
    (att,) = w.attempts(m, cid)
    assert att.outcome is Outcome.TRANSIENT and not att.counts_as_failure
    assert all((why or "").startswith(CLI_UPGRADE_KO) for why in claude_off(m).values())
    assert not any(st.disabled for st in offerings_of(m, "agy"))  # the other CLI keeps running
    assert "cli_stopped" in todo_kinds(w, m)
    (ev,) = about(w, m, core_mod.KIND_CLI_VERSION, "cli_upgrade")
    assert ev["level"] == "high"
    assert not rig.store.state("claude")["versions"]["2.1.337"]["rejected"]  # not a drift

    rig.build("2.1.338")  # the person (or the vendor's updater) updates
    w.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)
    w.settle(m)
    assert claude_off(m) == {} and "cli_stopped" not in todo_kinds(w, m)
    goal_done(w, m, gid)
    assert w.state(m, cid) is CardState.MERGED and rig.store.current("claude") == "2.1.338"


def test_a_drift_with_nothing_to_go_back_to_stops_that_cli_until_a_newer_one(rig: Rig) -> None:
    """A tested version the vendor broke, nothing before it: the same signal on a second
    card stops claude (review safety-1: one card alone does not); agy keeps running."""
    w = rig.world
    w.judge = BuildJudge()  # the broken build refuses its judges too: none clears the stop
    rig.build("2.1.337", "drift")
    assert rig.store.ensure_pinned(CAP).ok
    m = rig.start()
    gid, (cid, cid2, _eid) = w.ready(m, "CH1", "CH2")
    w.drive(m, lambda: "cli_stopped" in todo_kinds(w, m) and not m.running, timeout=120)
    w.settle(m)
    rbs = about(w, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert rbs and rbs[-1]["level"] == "high" and rbs[-1]["payload"]["to_version"] is None
    assert "cli_stopped" in todo_kinds(w, m)
    assert not any(st.disabled for st in offerings_of(m, "agy"))
    st = rig.store.state("claude")
    assert st["current"] == "2.1.337" and not st["versions"]["2.1.337"]["rejected"]

    assert rig.store.summary("claude")["stopped"]["why"] == "drift"  # orch-p0 cli status shows it

    rig.build("2.1.338")
    w.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)
    w.settle(m)
    assert claude_off(m) == {} and "cli_stopped" not in todo_kinds(w, m)
    goal_done(w, m, gid, timeout=180)
    assert w.state(m, cid) is CardState.MERGED and w.state(m, cid2) is CardState.MERGED
    st = rig.store.state("claude")
    assert (st["current"], st["previous"]) == ("2.1.338", None)  # 2.1.337 is no rollback target


def test_a_start_crash_the_mac_may_cause_rejects_no_tested_version(rig: Rig, tmp_path: Path) -> None:
    """Review safety-1: claude crashes at start without an init event while the Mac is out
    of file handles. That says nothing about the version: nothing is rolled back or
    rejected, the offerings go off as before (§5), and once the person turns them back on
    the card merges on the same tested version."""
    w = rig.world
    flag = tmp_path / "glitch"
    rig.build("2.1.336")
    assert rig.store.ensure_pinned(CAP).ok
    rig.build("2.1.337", "glitch", flag=flag)
    assert rig.store.follow_up(CAP).how == cliver.HOW_CODE_RANGE
    m = rig.start()
    flag.write_text("x", "utf-8")
    gid, (cid, _eid) = w.ready(m, "CH1")
    w.drive(m, lambda: bool(claude_off(m)) and not m.running, timeout=90)
    w.settle(m)
    st = rig.store.state("claude")
    assert (st["current"], st["previous"]) == ("2.1.337", "2.1.336")
    assert not any(e.get("rejected") for e in st["versions"].values())
    assert not about(w, m, core_mod.KIND_CLI_VERSION, "cli_rollback")
    assert "cli_stopped" not in todo_kinds(w, m)
    flag.unlink()  # the glitch is over; the person turns claude back on
    for oid in claude_off(m):
        w.ok(m, "offering_enable", {"offering_id": oid}, verified=True)
    goal_done(w, m, gid)
    assert w.state(m, cid) is CardState.MERGED and rig.store.current("claude") == "2.1.337"


def test_one_card_alone_cannot_reject_a_tested_version(rig: Rig) -> None:
    """Review safety-1: a single card whose runs drift (a worker could plant what makes the
    CLI refuse its launch) gets its offerings back after each drift, and from its second
    drift on waits like an infra retry; the tested version is never rejected for it."""
    w = rig.world
    rig.build("2.1.336")
    assert rig.store.ensure_pinned(CAP).ok
    rig.build("2.1.337", "drift")
    assert rig.store.follow_up(CAP).how == cliver.HOW_CODE_RANGE
    m = rig.start()
    _gid, (cid, _eid) = w.ready(m, "CH1")

    def drifts() -> int:
        return sum(a.outcome is Outcome.HARNESS_DRIFT for a in w.attempts(m, cid))

    w.drive(m, lambda: drifts() >= 2 and not m.running, timeout=120)
    w.settle(m)
    st = rig.store.state("claude")
    assert st["current"] == "2.1.337" and not st["versions"]["2.1.337"]["rejected"]
    assert set(st["versions"]["2.1.337"]["drift_cards"][cliver.DRIFT_CLI_REFUSED]) == {cid}
    assert int(store.kv_get(m.conn, kv_infra(cid), 0) or 0) >= 1  # the second drift waits
    assert not about(w, m, core_mod.KIND_CLI_VERSION, "cli_rollback")


def test_a_forced_update_ends_when_the_owner_accepts_a_newer_build(rig: Rig) -> None:
    """Review behaviour-4: the refusal comes before the init event, so the store names the
    pinned version the vendor refused; a newer build accepted by the owner (``orch-p0 cli
    accept``, here the store calls it makes) turns claude back on at the next recheck."""
    w = rig.world
    rig.build("2.1.337", "upgrade")
    assert rig.store.ensure_pinned(CAP).ok
    m = rig.start()
    _gid, (_cid, _eid) = w.ready(m, "CH1")
    w.drive(m, lambda: bool(claude_off(m)) and not m.running, timeout=90)
    w.settle(m)
    (notice,) = [n for n in store.list_notices(m.conn) if n.kind.value == "cli_stopped"]
    assert notice.args["version"] == "2.1.337" and notice.args["pinned_at"]
    assert rig.store.summary("claude")["stopped"]["why"] == "upgrade"
    fixed = rig.build("2.1.338")
    with rig.store.candidate(CAP, str(fixed)) as cand:
        p = rig.store.accept(CAP, cand, evidence={"run_id": "accept-claude-2.1.338-test", "checks": {}})
    assert p.ok and p.version == "2.1.338"  # pinned before the manager looked: nothing to follow
    w.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)
    w.settle(m)
    assert claude_off(m) == {} and "cli_stopped" not in todo_kinds(w, m)


def test_a_cli_turned_off_at_its_first_launch_is_looked_at_within_ten_minutes(rig: Rig) -> None:
    """Review behaviour-5: nothing could be pinned (below the tested range), the first
    launch turns claude off; the person installs a tested version as the '지금 할 일' says
    and it is pinned and back on within CLI_STOPPED_RECHECK_S, not 6 hours later."""
    w = rig.world
    rig.build("2.1.335")
    m = rig.start()
    _gid, (_cid, _eid) = w.ready(m, "CH1")
    w.drive(m, lambda: bool(claude_off(m)) and not m.running, timeout=90)
    w.settle(m)
    assert m._cli_follow_at - m.now() <= core_mod.CLI_STOPPED_RECHECK_S
    rig.build("2.1.337")
    w.clock.advance(core_mod.CLI_STOPPED_RECHECK_S + 1)
    w.settle(m)
    assert claude_off(m) == {} and rig.store.current("claude") == "2.1.337"
