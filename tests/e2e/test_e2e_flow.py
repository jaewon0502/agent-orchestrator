"""§14 P1a '잘 되는 경우' end to end, with real judge runs (DESIGN §3.1, §4.4, §8, §9.1, §17.3).

The manager runs with ``judge_run=None``: every verdict comes from a fake claude/agy
process launched by ``judge.run_judge`` through ``proc.run``, parsed by the real
adapters and checked by the real post-checks. R2 jobs run real pytest
(``LocalR2Backend``). Nothing here calls a model.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from e2e.harness import (
    CALC_WITH_MUL,
    CONFTEST,
    FLOW_TEST,
    POISON_ENV,
    TITLES,
    USAGE_MD,
    E2EWorld,
    MainRecorder,
    five_behaviours,
    five_cards,
    pid_gone,
    run_acceptance_on,
    sha256_text,
)
from orch.model import CardState, GoalState, Size
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import AGY_MODEL, RED_TEST, chores_goal

AGY = "agy.google_plan.default.high"
CLAUDE_ALT = "claude.claude_plan.alt_tier.high"


@pytest.mark.slow
def test_five_cards_of_an_example_repo_merge_without_a_person(world: E2EWorld, monkeypatch) -> None:
    """§14 P1a: a test card, its build, a chore, a plan card on a protected file and the e2e
    card merge with no human op after card_add; main never holds a red acceptance test."""
    five_card_flow(
        world, monkeypatch, host_id="docker_local", job_ids=lambda: [j.job_id for j in world.r2.jobs]
    )


def five_card_flow(
    world: E2EWorld,
    monkeypatch: pytest.MonkeyPatch,
    *,
    host_id: str,
    job_ids: Callable[[], list[str]],
    timeout: float = 240.0,
    **manager_kw: Any,
) -> None:
    """The five-card goal end to end; shared with the opt-in docker variant (test_e2e_docker)."""
    mains = MainRecorder().install(monkeypatch)
    m = world.start(**manager_kw)
    world.apply(m)
    gid = world.goal(m, "calc에 mul, 사용법 문서, 테스트 공용 fixture를 더한다")
    mains.shas.clear()  # registering the repo created main
    world.behave(five_behaviours())
    t1, b1, d1, p1, e1 = world.add_cards(m, gid, five_cards())
    assert world.card(m, p1).spec.size_planned is Size.STANDARD  # §9.3: plan on conftest.py

    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=timeout)

    assert [world.state(m, c) for c in (t1, b1, d1, p1, e1)] == [CardState.MERGED] * 5
    files = world.main_files(m)
    assert files["calc.py"] == CALC_WITH_MUL and files["tests/acceptance/test_mul.py"] == RED_TEST
    assert files["docs/usage.md"] == USAGE_MD and files["tests/conftest.py"] == CONFTEST
    assert files["tests/e2e/test_flow.py"] == FLOW_TEST
    assert not world.events(m, "held") and not world.events(m, "check_failed")

    # The pin: refs/orch/acceptance/<id> exists and the DB keeps the sha256 of each file (§3.1).
    c = m.canonical("R1")
    tcard = world.card(m, t1)
    assert tcard.acceptance_ref == f"refs/orch/acceptance/{t1}" and c.ref_value(tcard.acceptance_ref)
    assert dict(tcard.acceptance_hashes) == {"tests/acceptance/test_mul.py": sha256_text(RED_TEST)}
    ecard = world.card(m, e1)
    assert ecard.acceptance_ref and c.ref_value(ecard.acceptance_ref)

    # Every main the manager wrote passes the acceptance tests it holds (real pytest).
    # T1 merges inside B1's merge, so four writes: B1+T1, D1, P1, E2E (last).
    assert len(mains.shas) == 4, mains.shas
    for sha in mains.shas:
        res = run_acceptance_on(c, sha, ("tests/acceptance", "tests/e2e"))
        assert res is None or res.returncode == 0, (sha, res.stdout[-2000:] if res else None)
    merged = [e["subjects"]["card"] for e in world.events(m, "merged")]
    assert merged[-1] == e1 and {b1, d1, p1} <= set(merged)  # the test card rides on its build

    # Judges really ran: one process per verdict, cross-vendor every time (§8.4).
    rows = m.conn.execute("SELECT card_id, verdict, verifier_offering, served_model, diversity FROM verdicts")
    verdicts = {r["card_id"]: dict(r) for r in rows}
    assert set(verdicts) == {t1, b1, d1, p1, e1}
    assert {v["verdict"] for v in verdicts.values()} == {"PASS"}
    assert {v["diversity"] for v in verdicts.values()} == {"cross_vendor"}
    for cid in (b1, d1, p1):  # built on Claude: judged by agy, served model from agy's init
        assert verdicts[cid]["verifier_offering"] == AGY and verdicts[cid]["served_model"] == AGY_MODEL
    for cid in (t1, e1):  # written by agy (roles.test): judged by the other company
        assert verdicts[cid]["verifier_offering"] == CLAUDE_ALT and verdicts[cid]["served_model"] == "sonnet"
    judged = {j["title"]: j for j in world.judges()}
    assert set(judged) == set(TITLES.values())
    assert all(j["cwd"] != str(world.source) and "snapshot" in j["cwd"] for j in judged.values())
    for p in world.procs():
        assert pid_gone(p["pid"])

    # Builds went through the routed CLIs, one attempt each.
    for cid, harness in ((t1, "agy"), (b1, "claude"), (d1, "claude"), (p1, "claude"), (e1, "agy")):
        (att,) = world.attempts(m, cid)
        assert att.offering_id.split(".")[0] == harness and att.outcome is Outcome.SUCCEEDED

    # The ledger (원장, §12, §14 P1a): one row per worker attempt with its offering and
    # tokens, and one row per judge run (no attempt) with the judge's offering and model.
    ledger = [dict(r) for r in m.conn.execute("SELECT * FROM ledger ORDER BY id")]
    atts = {a.id: a for cid in (t1, b1, d1, p1, e1) for a in world.attempts(m, cid)}
    worker_rows = [r for r in ledger if r["attempt_id"] is not None]
    assert sorted(r["attempt_id"] for r in worker_rows) == sorted(atts), ledger
    for r in worker_rows:
        assert r["offering_id"] == atts[r["attempt_id"]].offering_id, r
        assert r["tokens_in"] > 0 and r["tokens_out"] > 0, r
        if r["offering_id"].startswith("claude."):  # Claude says which model served it
            assert r["served_model"], r
    judge_rows = [r for r in ledger if r["attempt_id"] is None]
    assert sorted((r["offering_id"], r["served_model"]) for r in judge_rows) == sorted(
        (v["verifier_offering"], v["served_model"]) for v in verdicts.values()
    ), ledger

    # One R2 place, asked once; every job belongs to this goal's attempts and merges.
    assert world.r2_hosts == [host_id]
    attempt_ids = {a.id for cid in (t1, b1, d1, p1, e1) for a in world.attempts(m, cid)}
    merge_ids = {r["id"] for r in m.conn.execute("SELECT id FROM merges")}
    jobs = job_ids()
    assert jobs and {j.split("-", 1)[0] for j in jobs} <= attempt_ids | merge_ids, jobs
    # Every merge was re-tested in R2, or reused a stored PASS of the same inputs (DN-13:
    # main had not moved since the attempt's checks) without an R2 job.
    reused = {e["subjects"]["merge"] for e in world.events(m, "recheck_reused")}
    rechecked = {j.split("-", 1)[0] for j in jobs} & merge_ids
    assert merge_ids == rechecked | reused and not rechecked & reused, (rechecked, reused)

    # No worker or judge saw another credential (§6.3).
    envs = world.envs()
    assert envs and len(envs) == len(world.procs())
    for name, env in envs.items():
        for key, value in POISON_ENV.items():
            assert env.get(key) != value, (name, key)
        assert not {k for k in env if k.startswith(("ANTHROPIC_", "OPENAI_", "GEMINI_", "AWS_", "GH_"))}, name


@pytest.mark.slow
def test_forced_exhaustion_of_the_first_offering_completes_on_the_second(world: E2EWorld) -> None:
    """§14 P1a: the fake claude prints the P0 rate-limit rejection; the real classify path
    marks the Claude account exhausted and the chore is done by agy. Its judge must be
    another company, so it waits for the reset, then a real Claude judge passes it."""
    m = world.start()
    reset = int(world.clock() + 3 * 3600)
    cards, plan = chores_goal("Q1")
    plan["C00001"] = [{"do": "quota", "reset": reset}, {"do": "done", "files": {"notes/Q1/a.txt": "work\n"}}]
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid, eid = world.add_cards(m, gid, cards)

    world.drive(m, lambda: cid in m.judge_waiting, timeout=60)
    first, second = world.attempts(m, cid)
    assert first.offering_id.startswith("claude.") and first.outcome is Outcome.QUOTA_EXHAUSTED
    assert not first.counts_as_failure
    assert second.offering_id.startswith("agy.") and second.outcome is Outcome.SUCCEEDED
    until = store.exhausted_until(m.conn, "anthropic:subscription", now=world.clock())
    assert until == reset
    assert not world.judges()  # no Claude judge was started while the account is spent

    world.clock.advance(reset - world.clock() + 1)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    assert world.state(m, cid) is CardState.MERGED
    first_judge = next(j for j in world.judges() if j["title"] == "문서 Q1")
    assert first_judge["harness"] == "claude" and first_judge["verdict"] == "PASS"
    assert store.get_lineage(m.conn, world.card(m, cid).lineage_id).strikes == 0


ONE_ROUTE = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },  # DN-24: test role
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
"""


@pytest.mark.slow
def test_eight_or_more_fake_cli_processes_run_at_once_on_one_key(world: E2EWorld) -> None:
    """§14 P1a: with roomy fake measurements and no rejection, one key runs 8+ at once.
    All ten ready chores must run together (a fixed cap of 8 or 9 would fail, '제한 삭제 확인').
    Counted by live fake-CLI pids, each in its own process group, all on one offering."""
    world.write_routes(ONE_ROUTE)
    m = world.start()
    slugs = [f"W{i}" for i in range(10)]
    cards, _ = chores_goal(*slugs)
    world.behave({f"C{i:05d}": [{"do": "sleep", "s": 60}] for i in range(1, len(cards) + 1)})
    world.apply(m)
    gid = world.goal(m)
    cids = world.add_cards(m, gid, cards)[:10]

    def live_workers() -> list[dict]:
        return [p for p in world.procs() if p["role"] == "worker" and not pid_gone(p["pid"])]

    def live_chores() -> list[dict]:
        return [p for p in live_workers() if p.get("card") in cids]

    def pgids_recorded() -> bool:
        # The manager stores a worker's group when a tick drains that worker thread's
        # on_spawn callback; a fake CLI can list itself in procs.jsonl before that tick.
        return {ra.card_id for ra in m.running.values() if ra.pgid} >= set(cids)

    # Every ready chore runs at once: a hidden fixed cap (8, 9) would leave some waiting.
    world.drive(m, lambda: len(live_chores()) == len(cids) and pgids_recorded(), timeout=120)
    alive = live_chores()
    assert len(cids) == 10 and {p["card"] for p in alive} == set(cids)
    assert len({p["pid"] for p in alive}) == 10
    workers = live_workers()
    assert len({p["pgid"] for p in workers}) == len(workers)  # one group per worker
    running = [a for a in store.list_running_attempts(m.conn) if a.card_id in cids]
    assert len(running) == 10
    assert {a.offering_id for a in running} == {"claude.claude_plan.alt_tier.medium"}
    assert {ra.pgid for ra in m.running.values() if ra.pgid} >= {p["pgid"] for p in alive}
    # The one credential is the same for all of them (one key).
    tokens = {
        env.get("CLAUDE_CODE_OAUTH_TOKEN") for name, env in world.envs().items() if name.startswith("claude-")
    }
    assert tokens == {world.creds.read("x")}
    world.ok(m, "stop")
    world.drive(m, lambda: not m.running, timeout=60, step=0)
    assert not live_workers()


BREACH_ROUTES = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "default", effort = "high" },
]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "default", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
"""


@pytest.mark.slow
def test_a_judge_that_runs_a_forbidden_tool_is_a_lock_breach(world: E2EWorld) -> None:
    """§7.2, §8.2: the agy judge reports a command tool that ran despite the R0 lockdown.
    The real post-check makes it ERROR (not counted), the router blocks that agy CLI
    version, and another judge (Claude, another model than the builder) passes the card."""
    world.write_routes(BREACH_ROUTES)
    m = world.start()
    cards, plan = chores_goal("LB1")
    world.behave(plan)
    world.judge_plan(
        {"문서 LB1": [{"verdict": {"verdict": "PASS", "findings": []}, "tool": "run_command"}, "PASS"]}
    )
    world.apply(m)
    gid = world.goal(m)
    cid, _eid = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120)

    rows = [dict(r) for r in m.conn.execute(f"SELECT * FROM verdicts WHERE card_id = '{cid}' ORDER BY rowid")]
    assert [r["verdict"] for r in rows] == ["ERROR", "PASS"]
    assert rows[0]["verifier_offering"] == AGY
    assert rows[1]["verifier_offering"] == "claude.claude_plan.default.high"
    assert rows[1]["diversity"] == "same_vendor_diff_model"
    assert store.get_lineage(m.conn, world.card(m, cid).lineage_id).strikes == 0
    first = next(j for j in world.judges() if j["title"] == "문서 LB1")
    assert first["harness"] == "agy" and first["tool"] == "run_command"
    # The breach blocks that agy CLI version: every agy offering is off until a person turns it on.
    off = {r["id"] for r in m.conn.execute("SELECT id FROM offerings WHERE disabled = 1")}
    assert AGY in off and all(o.startswith("agy.") for o in off)
    assert world.events(m, "offering_disabled")
