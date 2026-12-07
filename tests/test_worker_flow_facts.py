"""Worker-flow facts enforced by code: scope facts on snapshots (DN-03), restart resume and
the attempt end mark (DN-15), status-less and blocked results through the checks (DN-17),
files a snapshot cannot collect (DN-22). Fakes only: fake CLIs, local git, local R2."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import ids, pipeline
from orch.attempt import NO_STATUS_CHECK_REASON, NO_STATUS_REASON, snapshot_leaks
from orch.checks.nonexec import PathChange, path_rule_violations
from orch.gitops import Canonical, _glob_root
from orch.handoff import HANDOFF_SCOPE_VIOLATIONS, HANDOFF_UNCOLLECTED, render_worker_prompt
from orch.manager.checking import NO_STATUS_JUDGE_KO
from orch.manager.recovery import RESTART_REASON
from orch.manager.repos import kv_handoff
from orch.manager.schedule import OWNS_IGNORED_KO, kv_resume, kv_uncollected
from orch.model import KIND_ROLE, AttemptRecord, Card, CardKind, CardSpec, CardState, HoldKind
from orch.store import repo as store
from orch.types import Outcome
from test_attempt import env, fake_token, init_line, result_line  # noqa: F401  (env: fixture)
from test_gitops import git, git_cfg, main, repo, source, with_files  # noqa: F401  (fixtures)
from test_manager_fakes import World, sh_git
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

# --------------------------------------------------------------------------- DN-03 rules


def _spec(kind: CardKind = CardKind.CHORE, owns: tuple[str, ...] = ("notes/**",)) -> CardSpec:
    return CardSpec(slug="s", kind=kind, title="t", instructions="i", owns_paths=owns)


def test_path_rule_violations_are_sorted_pairs_without_the_content_rules() -> None:
    changes = [
        PathChange(path="src/b.py", status="M", new_mode="100644", old_mode="100644"),
        PathChange(path="notes/a.txt", status="A", new_mode="100644", old_mode=None),
        PathChange(path="src/b.py", status="M", new_mode="100644", old_mode="100644"),
        PathChange(path="notes/pyproject.toml", status="M", new_mode="100644", old_mode="100644"),
    ]
    got = path_rule_violations(changes, _spec(), acceptance_paths=())
    # pyproject.toml needs its contents (the full check after the run decides it).
    assert got == (("outside_owns", "src/b.py"),)


def test_scope_violations_on_a_snapshot_tree(repo: Canonical, main: str) -> None:  # noqa: F811
    start = repo.tree_of(main)
    tree = with_files(repo, start, {"src/extra.py": b"x = 1\n", "README.md": None, "docs/n.md": b"n\n"})
    collect = pipeline.pytest_collect(repo, start, criteria=())
    got = pipeline.scope_violations(
        repo,
        card=_spec(owns=("docs/**",)),
        from_tree=start,
        to_tree=tree,
        acceptance_paths=(),
        collect=collect,
    )
    assert got == (("outside_owns", "README.md"), ("outside_owns", "src/extra.py"))


# --------------------------------------------------------------------------- DN-22 git reads


def test_glob_roots() -> None:
    assert _glob_root("src/gen/**") == "src/gen/"
    assert _glob_root("src/gen/*.py") == "src/gen/"
    assert _glob_root("docs/") == "docs/"
    assert _glob_root("notes/x.log") == "notes/x.log"
    assert _glob_root("**/*.py") is None
    assert _glob_root("gen[12]/x.py") is None and _glob_root("src/gen[12]/**") == "src/"


def test_uncollected_lists_ignored_paths_and_nested_repos(repo: Canonical, main: str, tmp_path: Path) -> None:  # noqa: F811
    start = with_files(repo, repo.tree_of(main), {".gitignore": b"build/\n*.log\n__pycache__/\n"})
    wt = tmp_path / "wt"
    repo.materialize(start, wt)
    (wt / "build").mkdir()
    (wt / "build" / "out.bin").write_bytes(b"0123456789")
    (wt / "src" / "run.log").write_bytes(b"12345")
    (wt / "src" / "new.py").write_bytes(b"collected\n")  # untracked, not ignored: collected
    (wt / "__pycache__").mkdir()
    (wt / "__pycache__" / "a.pyc").write_bytes(b"cache")
    nested = wt / "src" / "vendor" / "lib"
    nested.mkdir(parents=True)
    sh_git(nested, "init", "-q")
    (nested / "x.py").write_bytes(b"abc")

    unc = repo.uncollected(wt, base_tree=start)
    assert unc.paths == ("build/", "src/run.log", "src/vendor/lib/")
    assert unc.more == 0 and unc.count == 3
    assert unc.bytes >= 10 + 5 + 3

    only_src = repo.uncollected(wt, base_tree=start, keep=lambda p: p.startswith("src/"), max_paths=1)
    assert only_src.paths == ("src/run.log",) and only_src.more == 1 and only_src.count == 2


def test_wholly_ignored_owns(repo: Canonical, main: str) -> None:  # noqa: F811
    tree = with_files(
        repo,
        repo.tree_of(main),
        {
            ".gitignore": b"gen/\nbuild/\n*.log\n!keep.log\n",
            "src/.gitignore": b"out/\n",
            "build/tracked.txt": b"tracked anyway\n",
        },
    )
    globs = [
        "gen/**",  # ignored, nothing tracked there
        "src/out/*.py",  # ignored by src/.gitignore
        "notes/x.log",  # one ignored file
        "keep.log",  # re-included
        "build/**",  # ignored but tracks a file
        "src/**",
        "**/*.py",
        "docs/",
    ]
    assert repo.wholly_ignored(tree, globs) == ["gen/**", "src/out/*.py", "notes/x.log"]
    assert repo.wholly_ignored(tree, ["**/*.py"]) == []


def test_snapshot_leaks_skip_text_the_start_tree_holds(repo: Canonical, main: str) -> None:  # noqa: F811
    tok = fake_token()
    start = repo.tree_of(main)
    assert snapshot_leaks(repo, start, with_files(repo, start, {"notes/a.txt": b"plain\n"})) == []
    found = snapshot_leaks(repo, start, with_files(repo, start, {"notes/a.txt": f"k={tok}\n".encode()}))
    assert [f.location for f in found] == ["file notes/a.txt:1"]
    known = with_files(repo, start, {"docs/example.txt": f"{tok}\n".encode()})
    assert snapshot_leaks(repo, known, with_files(repo, known, {"notes/a.txt": f"{tok}\n".encode()})) == []


# --------------------------------------------------------------------------- run_attempt


def _owning_plan(env, owns: tuple[str, ...]):  # noqa: F811
    plan = env.plan()
    spec = CardSpec(slug="new", kind=CardKind.CHORE, title="새 파일", instructions="쓴다", owns_paths=owns)
    card = Card(id="C00001", goal_id="G1", repo_id="R1", lineage_id="L1", spec=spec, state=CardState.RUNNING)
    return env.plan(card=card, prompt=plan.prompt)


def test_status_less_run_with_a_change_goes_to_the_checks(env) -> None:  # noqa: F811
    env.fake([init_line(env.worktree), result_line(structured=None)], write_files={"src/new.py": "x = 1\n"})
    res = env.run()
    assert res.outcome is Outcome.SUCCEEDED and not res.counts_as_failure
    assert res.reason == NO_STATUS_CHECK_REASON and res.worker_status is None and res.claims is None
    assert {c.path for c in res.changed} == {"src/new.py"}


def test_status_less_run_without_a_change_stays_a_task_fail(env) -> None:  # noqa: F811
    env.fake([init_line(env.worktree), result_line(structured=None)])
    res = env.run()
    assert res.outcome is Outcome.TASK_FAIL and res.counts_as_failure and res.reason == NO_STATUS_REASON


def test_attempt_lists_uncollected_files_under_owns(env) -> None:  # noqa: F811
    env.fake(
        [init_line(env.worktree), result_line()],
        write_files={".gitignore": "*.log\n", "src/new.py": "x\n", "src/run.log": "abc", "top.log": "zz"},
    )
    res = env.run(_owning_plan(env, ("src/**",)))
    assert res.outcome is Outcome.SUCCEEDED, res.reason
    assert res.uncollected is not None
    assert res.uncollected.paths == ("src/run.log",) and res.uncollected.bytes == 3


def test_prompt_says_ignored_files_are_not_collected() -> None:
    from orch.model import Goal, GoalState

    goal = Goal(id="G1", repo_id="R1", prompt="목표", state=GoalState.ACTIVE)
    card = Card(id="C00001", goal_id="G1", repo_id="R1", lineage_id="L1", spec=_spec(), state=CardState.READY)
    text = render_worker_prompt(goal, card)
    assert ".gitignore가 무시하는 파일" in text and "중첩 저장소" in text


# --------------------------------------------------------------------------- manager


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _commit_to_source(world: World, files: dict[str, str]) -> None:
    for rel, body in files.items():
        p = world.source / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(body, encoding="utf-8")
    sh_git(world.source, "add", "-A")
    sh_git(world.source, "commit", "-qm", "more")


def test_blocked_attempt_with_a_change_is_checked_then_held_and_resumed(world: World) -> None:
    m = world.start()
    half = {"do": "blocked", "files": {"notes/CH1/a.txt": "work\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [half, "nochange"]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    (att,) = world.attempts(m, cid)
    assert att.outcome is Outcome.SUCCEEDED and not att.counts_as_failure and att.result_tree
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED and hold.reason == "blocked: missing_env"
    assert hold.facts["checks"] == "pass" and hold.facts["check_report"]
    assert not any("문서 CH1" in str(c) for c in world.judge.calls)  # never judged (DN-17 b)
    assert store.get_lineage(m.conn, world.card(m, cid).lineage_id).strikes == 0
    seed = store.kv_get(m.conn, kv_resume(cid))
    assert seed == {"attempt": att.id, "start_tree": att.start_tree, "tree": att.result_tree}
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["check_report"] and h["worker_claims"]["done"] == "did it"
    mark = store.get_attempt_end_mark(m.conn, att.id)
    assert mark is not None and mark.worker_status == "blocked" and mark.changed
    # After the unhold the next attempt starts from the blocked attempt's snapshot (DN-17 c):
    # a worker that changes nothing more still hands in that work.
    world.ok(m, "unhold", {"target": cid}, verified=True)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    assert world.main_files(m)["notes/CH1/a.txt"] == "work\n"


def test_blocked_attempt_failing_its_checks_is_held_without_a_strike(world: World) -> None:
    m = world.start()
    bad = {"do": "blocked", "files": {"notes/CH1/a.txt": "w\n", "notes/stray.txt": "x\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [bad]})
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED
    assert hold.facts["checks"] == "fail" and hold.facts["test_ids"] == []
    assert store.get_lineage(m.conn, world.card(m, cid).lineage_id).strikes == 0
    # The final snapshot's scope facts (DN-03): one HIGH event per new (rule, path).
    (att,) = world.attempts(m, cid)
    facts = store.get_scope_facts(m.conn, att.id)
    assert facts is not None and facts.violations == (("outside_owns", "notes/stray.txt"),)
    evs = [e for e in world.events(m, "scope_violation") if e["subjects"].get("attempt") == att.id]
    assert [(e["level"], e["payload"]) for e in evs] == [
        ("high", {"rule": "outside_owns", "path": "notes/stray.txt"})
    ]
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h[HANDOFF_SCOPE_VIOLATIONS] == [["outside_owns", "notes/stray.txt"]]


def test_status_less_attempt_with_a_change_is_checked_and_judged(world: World) -> None:
    prompts: list[str] = []

    def judge(launch, adapter, **kw):
        prompts.append(" ".join(launch.argv))
        return world.judge(launch, adapter, **kw)

    m = world.start(judge_run=judge)
    _, (cid, _e) = world.ready(
        m, "CH1", behave={"C00001": [{"do": "nostatus", "files": {"notes/CH1/a.txt": "work\n"}}]}
    )
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    (att,) = world.attempts(m, cid)
    assert (
        att.outcome is Outcome.SUCCEEDED
        and att.reason == NO_STATUS_CHECK_REASON
        and not att.counts_as_failure
    )
    assert any("작업자 정형 보고 없음" in p and "문서 CH1" in p for p in prompts)
    assert NO_STATUS_JUDGE_KO.startswith("- 작업자 정형 보고 없음")


def test_scope_and_uncollected_facts_reach_the_handoff(world: World) -> None:
    _commit_to_source(world, {".gitignore": "*.log\n"})
    m = world.start()
    bad = {
        "do": "done",
        "files": {"notes/CH1/a.txt": "w\n", "notes/stray.txt": "x\n", "notes/CH1/run.log": "12345\n"},
    }
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [bad, "nochange"]})
    lineage = world.card(m, cid).lineage_id
    world.drive(m, lambda: store.get_lineage(m.conn, lineage).strikes == 1, timeout=60)
    att = world.attempts(m, cid)[0]
    unc = [e for e in world.events(m, "uncollected_files") if e["subjects"].get("attempt") == att.id]
    assert [(e["level"], e["payload"]) for e in unc] == [("warn", {"count": 1, "bytes": 6})]
    assert store.kv_get(m.conn, kv_uncollected(cid))["paths"] == ["notes/CH1/run.log"]
    assert [e["payload"]["path"] for e in world.events(m, "scope_violation")] == ["notes/stray.txt"]
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["check_report"] and h["last_outcome"]["outcome"] == "task_fail"
    assert h[HANDOFF_SCOPE_VIOLATIONS] == [["outside_owns", "notes/stray.txt"]]
    assert h[HANDOFF_UNCOLLECTED] == {"paths": ["notes/CH1/run.log"], "more": 0, "bytes": 6}


def test_card_whose_owns_are_all_ignored_is_held_before_a_run(world: World) -> None:
    _commit_to_source(world, {".gitignore": "notes/\n"})
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=60)
    hold = store.card_hold(m.conn, cid)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert hold.reason.startswith(OWNS_IGNORED_KO) and "notes/CH1/**" in hold.reason
    assert world.attempts(m, cid) == [] and world.attempts_by(cid) == 0


# --------------------------------------------------------------------------- DN-15 recovery


def _running_attempt(world: World, m, cid: str, files: dict[str, bytes]) -> tuple[AttemptRecord, str, str]:
    """A RUNNING card whose attempt the previous manager never ended, with a wip snapshot."""
    c = m.canonical(world.card(m, cid).repo_id)
    base = c.rev_parse("refs/heads/main")
    start = c.tree_of(base)
    card = world.card(m, cid)
    offering = store.list_offerings(m.conn)[0].offering.id
    aid = store.next_id(m.conn, ids.Kind.ATTEMPT)
    rec = AttemptRecord(
        id=aid,
        card_id=cid,
        lineage_id=card.lineage_id,
        role=KIND_ROLE[card.spec.kind],
        offering_id=offering,
        host_id="mac",
        base_sha=base,
        start_tree=start,
        started_at=world.clock(),
    )
    store.insert_attempt(m.conn, rec)
    assert store.set_card_state(m.conn, cid, CardState.RUNNING, expect=card.state)
    tree = with_files(c, start, files)
    snap = c.snapshot_wip(world.root, aid, base, tree=tree)
    return rec, snap.commit, snap.tree


def test_restart_resumes_from_the_wip_snapshot(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    rec, commit, tree = _running_attempt(world, m, cid, {"notes/CH1/a.txt": b"half\n"})
    assert m._recover_attempts(world.clock()) == [rec.id]
    assert world.state(m, cid) is CardState.READY
    att = store.get_attempt(m.conn, rec.id)
    assert att.outcome is Outcome.SUPERSEDED and att.reason == RESTART_REASON
    assert store.kv_get(m.conn, kv_resume(cid)) == {
        "attempt": rec.id,
        "start_tree": rec.start_tree,
        "tree": tree,
    }
    h = store.kv_get(m.conn, kv_handoff(cid))
    assert h["head_sha"] == commit and h["last_outcome"] == {
        "outcome": "superseded",
        "reason": RESTART_REASON,
    }


def test_restart_does_not_resume_a_snapshot_with_a_leak(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    rec, _, _ = _running_attempt(world, m, cid, {"notes/CH1/a.txt": f"k={fake_token()}\n".encode()})
    m._recover_attempts(world.clock())
    assert world.state(m, cid) is CardState.READY
    assert store.kv_get(m.conn, kv_resume(cid)) is None
    assert store.kv_get(m.conn, kv_handoff(cid)) is None


def test_restart_takes_the_done_path_from_a_committed_end_mark(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    rec, _, tree = _running_attempt(world, m, cid, {"notes/CH1/a.txt": b"work\n"})
    mark = store.AttemptEndMark(
        outcome=Outcome.SUCCEEDED,
        reason="",
        counts_as_failure=False,
        worker_status="done",
        blocked_reason=None,
        leaked=False,
        result_tree=tree,
        changed=True,
        claims=None,
        at=world.clock(),
    )
    with m.conn:
        store.set_attempt_end_mark(m.conn, rec.id, mark)
    m._recover_attempts(world.clock())
    att = store.get_attempt(m.conn, rec.id)
    assert att.outcome is Outcome.SUCCEEDED and att.result_tree == tree
    assert world.state(m, cid) is CardState.CHECKING
    # The checks and the judge take it from there; no new worker run.
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=90)
    assert world.attempts_by(cid) == 0
    assert world.main_files(m)["notes/CH1/a.txt"] == "work\n"


def test_restart_strikes_a_counted_end_mark(world: World) -> None:
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    rec, _, tree = _running_attempt(world, m, cid, {"notes/CH1/a.txt": b"work\n"})
    mark = store.AttemptEndMark(
        outcome=Outcome.TASK_FAIL,
        reason="실패",
        counts_as_failure=True,
        worker_status="done",
        blocked_reason=None,
        leaked=False,
        result_tree=tree,
        changed=True,
        claims=None,
        at=world.clock(),
    )
    with m.conn:
        store.set_attempt_end_mark(m.conn, rec.id, mark)
    m._recover_attempts(world.clock())
    assert store.get_attempt(m.conn, rec.id).counts_as_failure
    assert store.get_lineage(m.conn, rec.lineage_id).strikes == 1
    assert world.state(m, cid) is CardState.READY


def test_scope_pairs_are_cut_before_they_reach_the_main_thread_dn03() -> None:
    from orch.manager.schedule import cap_scope_pairs
    from orch.store import repo as store

    pairs = [("outside_owns", f"out/x{i:06d}") for i in range(10_000, 0, -1)]
    capped, total = cap_scope_pairs(pairs + pairs[:5])
    assert total == 10_000 and len(capped) == store.SCOPE_FACTS_MAX
    assert capped[0] == ("outside_owns", "out/x000001") and list(capped) == sorted(capped)
