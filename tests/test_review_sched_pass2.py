"""Review fixes (cluster sched), second pass.

R5 (a pattern match already in the start tree is not a new leak, stream and stderr
included), R82 (the tool-call cap follows the deadline), R81 (a locked keychain pauses
the offering, not the cards), R18/R26/R45 (a detection that may pass by itself turns
nothing off), R21 (a kept worktree is recorded and removed later).
"""

from __future__ import annotations

import dataclasses
from pathlib import Path

import pytest

import orch.attempt as attempt_mod
import orch.manager.schedule as sched
from orch import creds, proc
from orch.admission import Decision
from orch.gitops import GitError
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_attempt import TOKEN, Env, init_line, result_line, sh_git, tool_result_line, tool_use_line
from test_manager_admission import ONE_ROUTE
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

EXAMPLE_KEY = "AKIA" + "IOSFODNN7EXAMPLE"  # AWS's documentation key, built at run time
OTHER_KEY = "AKIA" + "Q7RS2TUV4WXY6Z23"  # same shape, not in any base tree


def _env_with_file(tmp_path: Path, rel: str, text: str) -> Env:
    """An Env whose base commit already holds ``rel``."""
    e = Env(tmp_path)
    src = tmp_path / "source"
    (src / rel).parent.mkdir(parents=True, exist_ok=True)
    (src / rel).write_text(text, encoding="utf-8")
    sh_git(src, "add", "-A")
    sh_git(src, "commit", "-qm", "fixture")
    e.canonical.run(["fetch", "-q", str(src), "+refs/heads/main:refs/heads/main"])
    e.base = e.canonical.rev_parse("refs/heads/main")
    e.start_tree = e.canonical.tree_of(e.base)
    return e


# --------------------------------------------------------------------------- R5


def test_read_then_edit_of_a_file_with_an_example_key_is_not_a_leak(tmp_path):
    """The checker's path: Claude's Edit needs a Read first, so the key is in a tool result."""
    e = _env_with_file(tmp_path, "docs/keys.md", f"예시 키: {EXAMPLE_KEY}\n")
    e.fake(
        [
            init_line(e.worktree),
            tool_use_line(1, "cat docs/keys.md"),
            tool_result_line(1, f"예시 키: {EXAMPLE_KEY}\n"),
            result_line(),
        ],
        write_files={"docs/keys.md": f"예시 키: {EXAMPLE_KEY}\n설명 한 줄 더\n"},
    )
    res = e.run()
    assert res.outcome is Outcome.SUCCEEDED
    assert res.leak_findings == ()  # before: LeakFinding(aws_access_key_id, 'event 2 ToolResult')


def test_example_key_echoed_from_an_untouched_file_or_on_stderr_is_not_a_leak(tmp_path):
    e = _env_with_file(tmp_path, "tests/fixtures/aws.json", f'{{"key": "{EXAMPLE_KEY}"}}\n')
    e.fake(
        [
            init_line(e.worktree),
            tool_use_line(1, "grep -r AKIA tests"),
            tool_result_line(1, f'tests/fixtures/aws.json:{{"key": "{EXAMPLE_KEY}"}}'),
            result_line(),
        ],
        write_files={"src/new.py": "x = 1\n", "docs/aws.md": f"복사한 예시 {EXAMPLE_KEY}\n"},
        stderr=f"debug {EXAMPLE_KEY}\n",
    )
    res = e.run()
    assert res.outcome is Outcome.SUCCEEDED and res.leak_findings == ()


def test_a_new_key_in_the_stream_is_still_reported(tmp_path):
    e = _env_with_file(tmp_path, "docs/keys.md", f"예시 키: {EXAMPLE_KEY}\n")
    e.fake(
        [
            init_line(e.worktree),
            tool_use_line(1, "env"),
            tool_result_line(1, f"AWS_ACCESS_KEY_ID={OTHER_KEY}\n예시 {EXAMPLE_KEY}"),
            result_line(),
        ],
        write_files={"src/new.py": "x = 1\n"},
    )
    res = e.run()
    found = [(f.kind, f.location, f.registered) for f in res.leak_findings]
    assert found == [("aws_access_key_id", "event 2 ToolResult", False)]


def test_the_attempts_own_credential_counts_even_when_the_tree_holds_it(tmp_path):
    e = _env_with_file(tmp_path, "notes/token.txt", f"{TOKEN}\n")
    e.fake(
        [init_line(e.worktree), tool_use_line(1, "cat notes/token.txt"), tool_result_line(1, TOKEN)],
        sleep="20",
    )
    res = e.run()
    assert res.leak_stop and any(f.registered for f in res.leak_findings)


def test_tree_lookup_failure_keeps_every_finding_and_never_puts_a_match_in_argv(tmp_path, monkeypatch):
    e = _env_with_file(tmp_path, "docs/keys.md", f"예시 키: {EXAMPLE_KEY}\n")
    seen: list[list[str]] = []
    real = e.canonical.run

    def run(args, **kw):
        seen.append(list(args))
        if args and args[0] == "grep":
            assert EXAMPLE_KEY.encode() in kw["input"]
            raise GitError(list(args), 2, b"boom")
        return real(args, **kw)

    monkeypatch.setattr(e.canonical, "run", run)
    e.fake(
        [
            init_line(e.worktree),
            tool_use_line(1, "cat docs/keys.md"),
            tool_result_line(1, EXAMPLE_KEY),
            result_line(),
        ],
        write_files={"src/new.py": "x = 1\n"},
    )
    res = e.run()
    assert [f.location for f in res.leak_findings] == ["event 2 ToolResult"]
    assert any(a and a[0] == "grep" for a in seen)
    assert not any(EXAMPLE_KEY in x for a in seen for x in a)


# --------------------------------------------------------------------------- R82


def test_tool_call_cap_follows_the_deadline(tmp_path):
    e = Env(tmp_path)
    assert attempt_mod.tool_call_cap(30) == attempt_mod.ATTEMPT_MAX_TOOL_CALLS
    four_hours = 4 * 3600.0
    assert attempt_mod.tool_call_cap(four_hours) == 240 * attempt_mod.ATTEMPT_TOOL_CALLS_PER_MIN
    assert e.plan(timeout_s=four_hours).tool_call_limit == 2880  # before: 500 for every card
    assert e.plan(max_tool_calls=7).tool_call_limit == 7
    assert e.plan(max_tool_calls=None).tool_call_limit is None


def test_run_attempt_passes_the_deadline_cap_to_proc(tmp_path, monkeypatch):
    e = Env(tmp_path)
    got: list[int | None] = []
    real = proc.run

    def run(*a, **kw):
        got.append(kw.get("max_tool_calls"))
        return real(*a, **kw)

    monkeypatch.setattr(attempt_mod.proc, "run", run)
    e.fake([init_line(e.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})
    e.run(e.plan(timeout_s=3 * 3600.0))
    assert got == [3 * 60 * attempt_mod.ATTEMPT_TOOL_CALLS_PER_MIN]
    with pytest.raises(ValueError):
        e.run(e.plan(attempt_id="A2", max_tool_calls="lots"))


# --------------------------------------------------------------------------- R18 / R26 / R45


@pytest.mark.parametrize(
    ("text", "transient"),
    [
        ("claude: timeout", True),
        ("claude: exe_launch_failed", True),
        ("claude: timeout; exe_launch_failed", True),
        ("claude: timeout; version_out_of_range", False),
        ("claude: exe_missing", False),
        ("claude: missing_flags", False),
        ("boom", False),
    ],
)
def test_detection_codes_decide_whether_the_harness_goes_off(text, transient):
    assert sched.HarnessUnavailable.from_error("claude", RuntimeError(text)).transient is transient


def test_detection_problems_on_the_error_are_read_first():
    class E(Exception):
        problems = (type("P", (), {"code": "timeout"})(),)

    assert sched.HarnessUnavailable.from_error("claude", E("anything")).transient


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _harness(m, offering_id: str) -> str:
    return next(o.offering.harness for o in store.list_offerings(m.conn) if o.offering.id == offering_id)


def test_detection_timeout_retries_and_turns_nothing_off(world):
    calls = {"claude": 0}

    def exe_for(harness: str) -> str:
        if harness == "claude":
            calls["claude"] += 1
            if calls["claude"] == 1:
                raise RuntimeError("claude: timeout")  # PinnedExe: `--version` was slow
        return str(world.bin / harness)

    m = world.start(exe_for=exe_for)
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 2, timeout=60)
    a1, a2 = world.attempts(m, c1)[:2]
    assert a1.outcome is Outcome.TRANSIENT and "CLI 확인이 잠시 실패함" in a1.reason
    assert _harness(m, a2.offering_id) == "agy"  # the failed offering is avoided once
    # Before: every claude offering was turned off until a person turned it on.
    assert not any(o.disabled for o in store.list_offerings(m.conn))


# --------------------------------------------------------------------------- R81


def test_locked_keychain_pauses_the_offering_and_holds_no_card(world, monkeypatch):
    world.write_routes(ONE_ROUTE)  # chores on claude only
    locked = [True]
    real = world.creds.read

    def read(account: str):
        if locked[0]:
            raise creds.CredentialReadError("키체인을 읽지 못했습니다 (security 종료 코드 36)")
        return real(account)

    monkeypatch.setattr(world.creds, "read", read)
    m = world.start()
    _, cids = world.ready(m, "CH1", "CH2")
    c1, c2 = cids[:2]
    n = sched.INFRA_HOLD_AFTER + 2
    world.drive(m, lambda: len(world.attempts(m, c1)) + len(world.attempts(m, c2)) >= n, timeout=90)
    world.settle(m)
    # Before: each card held after INFRA_HOLD_AFTER keychain failures, one by one.
    assert world.state(m, c1) is not CardState.HELD and world.state(m, c2) is not CardState.HELD
    assert not any(o.disabled for o in store.list_offerings(m.conn))
    pauses = [
        e
        for e in world.events(m, "offering_disabled")
        if e["payload"]["reason"].startswith(sched.KEYCHAIN_WAIT_REASON)
    ]
    assert len(pauses) == 1 and pauses[0]["payload"]["temporary"] is True
    assert pauses[0]["level"] == "warn"
    st = m.offering_statuses(m.stops())
    claude = [s for oid, s in st.items() if _harness(m, oid) == "claude"]
    assert len(claude) >= 2  # the chore and the verify offering share one credential
    assert all(s.disabled_reason == sched.KEYCHAIN_WAIT_REASON for s in claude)
    assert not any(s.disabled for oid, s in st.items() if _harness(m, oid) == "agy")
    locked[0] = False
    world.drive(
        m,
        lambda: world.state(m, c1) not in (CardState.READY, CardState.RUNNING),
        timeout=90,
    )
    assert world.state(m, c1) is not CardState.HELD
    assert not m._keychain_waits()  # a credential that was read ends the pause


# --------------------------------------------------------------------------- R21


def test_kept_worktree_is_recorded_and_removed_later(world, monkeypatch):
    real = attempt_mod._final_snapshot
    failed: list[str] = []

    def final_snapshot(canonical, worktree, plan, *rest):
        # Only the first attempt of this world's chore card. The e2e test card runs at the same
        # time and can reach its snapshot first; a thread of an earlier test never matches.
        if not failed and plan.card.id == "C00001" and str(canonical.path).startswith(str(world.root)):
            failed.append(plan.attempt_id)
            return None, "RepoLockTimeout: busy"
        return real(canonical, worktree, plan, *rest)

    monkeypatch.setattr(attempt_mod, "_final_snapshot", final_snapshot)
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    assert c1 == "C00001"
    world.drive(m, lambda: bool(world.attempts(m, c1)) and world.attempts(m, c1)[0].ended_at is not None)
    a1 = world.attempts(m, c1)[0]
    wt = world.paths.worktree(a1.id)
    assert failed == [a1.id]
    assert a1.outcome is Outcome.TRANSIENT and wt.exists()
    fin = [e for e in world.events(m, "attempt_finished") if e["subjects"].get("attempt") == a1.id]
    assert fin and fin[0]["payload"].get("kept_worktree") == str(wt), (fin, world.describe(m))
    assert a1.id in store.kv_get(m.conn, sched.KEPT_WORKTREES_KV)
    world.clock.advance(sched.KEPT_WORKTREE_TTL_S + 1)
    m.tick()
    # Before: nothing ever removed it.
    assert not wt.exists() and a1.id not in (store.kv_get(m.conn, sched.KEPT_WORKTREES_KV) or {})


def test_kept_worktree_goes_when_its_card_is_cancelled(world, monkeypatch):
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    wt = world.paths.worktree("A9")
    wt.mkdir(parents=True)
    (wt / "f.txt").write_text("work\n", encoding="utf-8")
    with m.conn:
        m._record_kept_worktree("A9", c1)
    assert m.sweep_kept_worktrees() == 0 and wt.exists()  # the card is still live
    with m.conn:
        store.set_card_state(m.conn, c1, CardState.CANCELLED, now=m.now())
    assert m.sweep_kept_worktrees() == 1 and not wt.exists()
    assert store.kv_get(m.conn, sched.KEPT_WORKTREES_KV) == {}


def test_worktree_left_by_a_raising_attempt_is_recorded_too(world, monkeypatch):
    real = sched.run_attempt
    raised: list[str] = []

    def run(plan, **kw):
        if raised:
            return real(plan, **kw)
        raised.append(plan.attempt_id)
        kw["paths"].worktree(plan.attempt_id).mkdir(parents=True)  # made, then a callback raised
        raise RuntimeError("callback")

    monkeypatch.setattr(sched, "run_attempt", run)
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: bool(raised) and world.attempts(m, c1)[0].ended_at is not None)
    aid = raised[0]
    fin = [e for e in world.events(m, "attempt_finished") if e["subjects"].get("attempt") == aid]
    assert fin[0]["payload"]["kept_worktree"] == str(world.paths.worktree(aid))
    assert aid in store.kv_get(m.conn, sched.KEPT_WORKTREES_KV)


def test_short_disk_reclaims_kept_worktrees_of_live_cards(world, monkeypatch):
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    wt = world.paths.worktree("A9")
    wt.mkdir(parents=True)
    with m.conn:
        m._record_kept_worktree("A9", c1)
    nums = {"disk_free": 1 << 30, "disk_floor": 16 << 30}
    refuse = Decision(admit=False, reasons_ko=("디스크 부족: 1.0 GiB < 16.0 GiB",), numbers=nums)
    monkeypatch.setattr(m.places, "admit", lambda *a, **kw: refuse)
    m.tick()
    assert world.state(m, c1) is CardState.READY and not wt.exists()


def test_attempt_result_names_the_kept_worktree(tmp_path, monkeypatch):
    e = Env(tmp_path)
    monkeypatch.setattr(attempt_mod, "_final_snapshot", lambda *a, **kw: (None, "RepoLockTimeout: busy"))
    e.fake([init_line(e.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})
    res = e.run()
    assert res.kept_worktree == e.worktree and e.worktree.exists()
    assert attempt_mod.remove_worktree(e.worktree) is None and not e.worktree.exists()
    monkeypatch.undo()
    e2 = Env(tmp_path / "b")
    e2.fake([init_line(e2.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})
    assert e2.run().kept_worktree is None


def test_replacing_the_deadline_moves_the_cap(tmp_path):
    plan = Env(tmp_path).plan()
    assert dataclasses.replace(plan, timeout_s=2 * 3600.0).tool_call_limit == 120 * 12


def test_keychain_pause_grows_only_on_a_retest_and_warns_once(world):
    m = world.start()
    world.ready(m, "CH1")
    off = next(o.offering for o in store.list_offerings(m.conn) if o.offering.harness == "claude")
    m.keychain_pause(off, "잠김")
    m.keychain_pause(off, "잠김")  # a second attempt that asked before the pause began
    until, n = m._keychain_waits()[off.limit_owner]
    assert n == 1 and until == m.now() + sched.KEYCHAIN_BACKOFF_S
    world.clock.advance(sched.KEYCHAIN_BACKOFF_S + 1)
    m.keychain_pause(off, "잠김")  # the retest failed too
    until, n = m._keychain_waits()[off.limit_owner]
    assert n == 2 and until == m.now() + 2 * sched.KEYCHAIN_BACKOFF_S
    pauses = [
        e
        for e in world.events(m, "offering_disabled")
        if e["payload"]["reason"].startswith(sched.KEYCHAIN_WAIT_REASON)
    ]
    assert len(pauses) == 1
    m.keychain_answered(off)
    assert not m._keychain_waits()
