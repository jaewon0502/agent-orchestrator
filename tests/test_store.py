"""orch.store: schema migration, transactions, ids and DAO round trips."""

from __future__ import annotations

import os
import sqlite3
import stat

import pytest

from orch import ids
from orch.model import (
    Acceptance,
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    Diversity,
    DoneCriterion,
    Effect,
    Expect,
    Finding,
    Goal,
    GoalState,
    MergeStatus,
    Offering,
    Repo,
    RoleName,
    Size,
    Verdict,
    VerdictValue,
)
from orch.store import db as dbmod
from orch.store import repo as r
from orch.store.db import SCHEMA_VERSION, migrate, open_db
from orch.types import Outcome

T0 = 1_000_000.0


@pytest.fixture
def conn(tmp_path):
    c = open_db(tmp_path / "orch.db")
    migrate(c)
    yield c
    c.close()


def mode(path) -> int:
    return stat.S_IMODE(os.stat(path).st_mode)


# ---------------------------------------------------------------------------
# helpers


def add_repo(conn, rid="R1"):
    repo = Repo(id=rid, source_path=f"/src/{rid}", canonical_path=f"/state/repos/{rid}.git")
    r.insert_repo(conn, repo, now=T0)
    return repo


def add_goal(conn, gid="G1", rid="R1"):
    goal = Goal(id=gid, repo_id=rid, prompt="검색 기능을 만든다", state=GoalState.ACTIVE, milestone="v1")
    r.insert_goal(conn, goal, now=T0)
    return goal


def full_spec(slug="E2-L3", depends_on=(), acceptance_card="C00002") -> CardSpec:
    return CardSpec(
        slug=slug,
        kind=CardKind.BUILD,
        title="rank results",
        instructions="입력: 질의. 기대 출력: 정렬된 목록. 경계: 빈 질의.",
        depends_on=tuple(depends_on),
        owns_paths=("src/search/**",),
        acceptance=Acceptance(
            card=acceptance_card, paths=("tests/acceptance/search/**",), test_ids=("t1", "t2")
        ),
        done_criteria=(
            DoneCriterion(
                runner="pytest",
                argv=("pytest", "tests/acceptance/search", "-q"),
                expect=Expect(tests_min=2, failed=0, skipped=0),
            ),
        ),
        size_planned=Size.STANDARD,
        effect_request=Effect.SE2,
        untrusted_inputs=True,
        timeout_min=30,
        context_files=("docs/contracts/search.schema.json",),
        milestone="v1",
        artifact_out_est_gb=0.1,
        input_refs=("a1",),
        end_to_end=False,
    )


def simple_spec(slug, kind=CardKind.CHORE, depends_on=()) -> CardSpec:
    return CardSpec(slug=slug, kind=kind, title=slug, instructions="do it", depends_on=tuple(depends_on))


def make_card(cid, lineage, spec, goal="G1", repo="R1", state=CardState.WAITING) -> Card:
    return Card(id=cid, goal_id=goal, repo_id=repo, lineage_id=lineage, spec=spec, state=state)


@pytest.fixture
def base(conn):
    """Repo R1, goal G1, lineage L1."""
    add_repo(conn)
    add_goal(conn)
    lid = r.create_lineage(conn, "R1", owns_paths=["src/a/**"], test_ids=["t1"], now=T0)
    return lid


# ---------------------------------------------------------------------------
# db


def test_migrate_creates_schema_and_is_idempotent(tmp_path):
    c = open_db(tmp_path / "orch.db")
    assert dbmod.user_version(c) == 0
    assert migrate(c) == SCHEMA_VERSION == 2
    tables = {row[0] for row in c.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
    for t in (
        "repos goals cards card_deps lineages attempts verdicts merges ledger offerings limit_state "
        "events hosts host_samples policy_snapshots messages inbox stops kv id_counters"
    ).split():
        assert t in tables
    before = c.execute("SELECT sql FROM sqlite_master ORDER BY name").fetchall()
    assert migrate(c) == SCHEMA_VERSION
    assert migrate(c) == SCHEMA_VERSION
    assert c.execute("SELECT sql FROM sqlite_master ORDER BY name").fetchall() == before
    c.close()
    # A second process opening the same file sees the migrated schema.
    c2 = open_db(tmp_path / "orch.db")
    assert migrate(c2) == SCHEMA_VERSION
    c2.close()


def test_migrate_refuses_newer_db(tmp_path):
    c = open_db(tmp_path / "orch.db")
    c.execute("PRAGMA user_version = 99")
    with pytest.raises(RuntimeError, match="새 버전"):
        migrate(c)
    c.close()


def test_migration_scripts_split_into_statements():
    for script in dbmod.MIGRATIONS:
        stmts = dbmod._statements(script)
        assert stmts and all(sqlite3.complete_statement(s) for s in stmts)


def test_pragmas_and_file_modes(tmp_path):
    path = tmp_path / "orch.db"
    c = open_db(path)
    migrate(c)
    assert c.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    assert c.execute("PRAGMA foreign_keys").fetchone()[0] == 1
    assert c.execute("PRAGMA busy_timeout").fetchone()[0] == dbmod.BUSY_TIMEOUT_MS
    r.kv_set(c, "paused", True)
    assert mode(path) == 0o600
    wal = tmp_path / "orch.db-wal"
    assert wal.exists() and mode(wal) == 0o600
    c.close()


def test_open_db_tightens_existing_loose_file(tmp_path):
    path = tmp_path / "orch.db"
    path.touch()
    os.chmod(path, 0o644)
    open_db(path).close()
    assert mode(path) == 0o600


def test_readonly_connection(tmp_path):
    path = tmp_path / "orch.db"
    with pytest.raises(FileNotFoundError):
        open_db(path, readonly=True)
    rw = open_db(path)
    migrate(rw)
    add_repo(rw)
    ro = open_db(path, readonly=True)
    assert r.get_repo(ro, "R1") is not None
    with pytest.raises(sqlite3.OperationalError):
        ro.execute("DELETE FROM repos")
    with pytest.raises(sqlite3.OperationalError):
        r.kv_set(ro, "paused", True)
    # The writer keeps working while a reader is open (WAL).
    r.kv_set(rw, "paused", True)
    assert r.kv_get(ro, "paused") is True
    ro.close()
    rw.close()


def test_with_conn_is_a_nestable_transaction(conn):
    with conn:
        add_repo(conn, "R1")
        try:
            with conn:
                add_repo(conn, "R2")
                raise RuntimeError("inner fails")
        except RuntimeError:
            pass
        add_repo(conn, "R3")
    assert [x.id for x in r.list_repos(conn)] == ["R1", "R3"]

    with pytest.raises(RuntimeError):
        with conn:
            add_repo(conn, "R4")
            with conn:
                add_repo(conn, "R5")
            raise RuntimeError("outer fails")
    assert [x.id for x in r.list_repos(conn)] == ["R1", "R3"]
    assert not conn.in_transaction


def test_next_id_is_sequential_and_per_kind(conn, tmp_path):
    cards = [r.next_id(conn, ids.Kind.CARD) for _ in range(30)]
    assert cards[:3] == ["C00001", "C00002", "C00003"]
    assert cards[-1] == "C00030"
    assert len(set(cards)) == 30
    assert r.next_id(conn, ids.Kind.GOAL) == "G1"
    assert r.next_id(conn, ids.Kind.ATTEMPT) == "A1"
    assert r.next_id(conn, ids.Kind.CARD) == "C00031"
    conn.close()
    c2 = open_db(tmp_path / "orch.db")
    assert r.next_id(c2, ids.Kind.CARD) == "C00032"
    c2.close()


def test_next_id_rolled_back_with_outer_transaction(conn):
    assert r.next_id(conn, ids.Kind.REPO) == "R1"
    with pytest.raises(RuntimeError):
        with conn:
            assert r.next_id(conn, ids.Kind.REPO) == "R2"
            raise RuntimeError
    assert r.next_id(conn, ids.Kind.REPO) == "R2"


# ---------------------------------------------------------------------------
# repos, goals


def test_repo_round_trip(conn):
    repo = Repo(
        id="R1",
        source_path="/src/x",
        canonical_path="/state/repos/R1.git",
        default_branch="trunk",
        remote_url="git@example.invalid:o/x.git",
        public=False,
    )
    r.insert_repo(conn, repo, now=T0)
    assert r.get_repo(conn, "R1") == repo
    assert r.repo_by_source_path(conn, "/src/x") == repo
    assert r.repo_by_source_path(conn, "/nope") is None
    assert r.list_repos(conn) == [repo]
    with pytest.raises(sqlite3.IntegrityError):
        r.insert_repo(conn, Repo(id="R2", source_path="/src/x", canonical_path="/y"))
    r.insert_repo(conn, Repo(id="R3", source_path="/src/z", canonical_path="/z"))
    assert r.get_repo(conn, "R3").public is None


def test_goal_round_trip_and_state(conn):
    add_repo(conn)
    goal = Goal(
        id="G1", repo_id="R1", prompt="원문 그대로\n둘째 줄", state=GoalState.NEEDS_CARDS, created_at=T0
    )
    r.insert_goal(conn, goal, now=T0 + 5)
    assert r.get_goal(conn, "G1") == goal
    r.set_goal_state(conn, "G1", GoalState.ACTIVE, now=T0 + 10)
    assert r.get_goal(conn, "G1").state is GoalState.ACTIVE
    assert [g.id for g in r.list_goals(conn, states=[GoalState.ACTIVE])] == ["G1"]
    assert r.list_goals(conn, repo_id="R9") == []
    with pytest.raises(KeyError):
        r.set_goal_state(conn, "G9", GoalState.DONE)
    with pytest.raises(sqlite3.IntegrityError):
        r.insert_goal(conn, Goal(id="G2", repo_id="R9", prompt="x", state=GoalState.ACTIVE))


# ---------------------------------------------------------------------------
# cards


def test_card_spec_json_round_trip():
    spec = full_spec(depends_on=["C00002"])
    assert r.spec_from_json(r.spec_to_json(spec)) == spec
    # Canonical: same spec, same text.
    assert r.spec_to_json(spec) == r.spec_to_json(full_spec(depends_on=["C00002"]))
    bare = CardSpec(slug="s", kind=CardKind.TEST, title="t", instructions="i", end_to_end=True)
    assert r.spec_from_json(r.spec_to_json(bare)) == bare


def test_insert_cards_with_deps_round_trip(conn, base):
    test_card = make_card("C00002", base, simple_spec("E2-T3", CardKind.TEST))
    build_card = make_card("C00001", base, full_spec(depends_on=["C00002"]), state=CardState.READY)
    r.insert_cards(conn, [build_card, test_card], now=T0)
    got = r.get_card(conn, "C00001")
    assert got.spec == build_card.spec
    assert got.state is CardState.READY
    assert got.lineage_id == base
    assert got.created_at == T0
    assert r.card_dependencies(conn, "C00001") == ["C00002"]
    assert r.card_dependents(conn, "C00002") == ["C00001"]
    assert [c.id for c in r.list_cards(conn, goal_id="G1")] == ["C00001", "C00002"]
    assert [c.id for c in r.list_cards(conn, states=[CardState.READY])] == ["C00001"]
    assert [c.id for c in r.list_cards(conn, repo_id="R1", states=[CardState.WAITING])] == ["C00002"]
    assert r.list_cards(conn, lineage_id="L99") == []
    assert r.get_card(conn, "C09999") is None


def test_insert_cards_rolls_back_whole_batch(conn, base):
    ok = make_card("C00001", base, simple_spec("a"))
    bad = make_card("C00002", base, simple_spec("b", depends_on=["C00077"]))  # no such card
    with pytest.raises(sqlite3.IntegrityError):
        r.insert_cards(conn, [ok, bad], now=T0)
    assert r.list_cards(conn) == []
    assert conn.execute("SELECT COUNT(*) FROM card_deps").fetchone()[0] == 0

    dup = make_card("C00003", base, simple_spec("a"))  # slug unique per goal
    with pytest.raises(sqlite3.IntegrityError):
        r.insert_cards(conn, [ok, dup], now=T0)
    assert r.list_cards(conn) == []

    with pytest.raises(sqlite3.IntegrityError):  # unknown lineage
        r.insert_cards(conn, [make_card("C00004", "L42", simple_spec("c"))])
    assert r.list_cards(conn) == []


def test_card_state_cas_acceptance_and_hold(conn, base):
    r.insert_cards(conn, [make_card("C00001", base, simple_spec("a"))], now=T0)
    assert r.set_card_state(conn, "C00001", CardState.READY, expect=CardState.WAITING)
    assert not r.set_card_state(conn, "C00001", CardState.RUNNING, expect=[CardState.WAITING])
    assert r.get_card(conn, "C00001").state is CardState.READY
    assert r.set_card_state(conn, "C00001", CardState.RUNNING)
    with pytest.raises(KeyError):
        r.set_card_state(conn, "C00099", CardState.READY)

    r.set_acceptance(conn, "C00001", "deadbeef", [("tests/b.py", "h2"), ("tests/a.py", "h1")], now=T0)
    card = r.get_card(conn, "C00001")
    assert card.acceptance_ref == "deadbeef"
    assert card.acceptance_hashes == (("tests/a.py", "h1"), ("tests/b.py", "h2"))

    assert r.hold_card(conn, "C00001", "3연속 실패")
    card = r.get_card(conn, "C00001")
    assert card.state is CardState.HELD and card.hold_reason == "3연속 실패"
    assert r.unhold_card(conn, "C00001")
    card = r.get_card(conn, "C00001")
    # Its acceptance tests are pinned (acceptance_ref set): back to PINNED, not a new attempt.
    assert card.state is CardState.PINNED and card.hold_reason is None
    assert not r.unhold_card(conn, "C00001")  # not held
    assert r.hold_card(conn, "C00001", "again")
    assert r.unhold_card(conn, "C00001", to_state=CardState.WAITING)
    assert r.get_card(conn, "C00001").state is CardState.WAITING

    r.set_card_state(conn, "C00001", CardState.MERGED)
    assert not r.hold_card(conn, "C00001", "late")
    assert r.get_card(conn, "C00001").state is CardState.MERGED


# ---------------------------------------------------------------------------
# lineages


def test_lineage_strikes_hold_and_scope(conn, base):
    lin = r.get_lineage(conn, base)
    assert lin.id == "L1" and lin.owns_paths == ("src/a/**",) and lin.test_ids == ("t1",)
    assert (lin.strikes, lin.superseded_streak, lin.held) == (0, 0, False)
    assert [r.add_strike(conn, base) for _ in range(3)] == [1, 2, 3]
    assert r.add_superseded(conn, base) == 1
    r.hold_lineage(conn, base, "3연속 실패", now=T0)
    lin = r.get_lineage(conn, base)
    assert lin.held and lin.hold_reason == "3연속 실패"
    assert [x.id for x in r.list_lineages(conn, "R1", held=True)] == [base]
    r.unhold_lineage(conn, base)
    lin = r.get_lineage(conn, base)
    assert (lin.held, lin.hold_reason, lin.strikes, lin.superseded_streak) == (False, None, 0, 0)
    r.add_strike(conn, base)
    r.reset_strikes(conn, base)
    r.add_superseded(conn, base)
    r.reset_superseded(conn, base)
    lin = r.get_lineage(conn, base)
    assert (lin.strikes, lin.superseded_streak) == (0, 0)

    lin = r.extend_lineage(conn, base, owns_paths=["src/b/**", "src/a/**"], test_ids=["t2"])
    assert lin.owns_paths == ("src/a/**", "src/b/**") and lin.test_ids == ("t1", "t2")
    l2 = r.create_lineage(conn, "R1")
    assert l2 == "L2"
    assert [x.id for x in r.list_lineages(conn, "R1")] == ["L1", "L2"]
    with pytest.raises(KeyError):
        r.add_strike(conn, "L99")
    with pytest.raises(KeyError):
        r.extend_lineage(conn, "L99", owns_paths=["x"])


# ---------------------------------------------------------------------------
# attempts, verdicts, ledger


def make_attempt(aid="A1", card="C00001", lineage="L1") -> AttemptRecord:
    return AttemptRecord(
        id=aid,
        card_id=card,
        lineage_id=lineage,
        role=RoleName.BUILD,
        offering_id="claude.claude_plan.default.high",
        host_id="mac",
        base_sha="a" * 40,
        start_tree="b" * 40,
        started_at=T0,
    )


def test_attempt_round_trip_and_finish(conn, base):
    r.insert_cards(conn, [make_card("C00001", base, simple_spec("a"))])
    att = make_attempt()
    r.insert_attempt(conn, att)
    assert r.get_attempt(conn, "A1") == att
    assert [a.id for a in r.list_running_attempts(conn)] == ["A1"]
    r.set_attempt_pgid(conn, "A1", 4242)
    usage = r.AttemptUsage(served_model="m", tokens_in=10, tokens_out=5, cache_read_tokens=3, usd_est=0.01)
    assert r.finish_attempt(
        conn,
        "A1",
        outcome=Outcome.TASK_FAIL,
        reason="검사 실패",
        result_tree="c" * 40,
        counts_as_failure=True,
        usage=usage,
        ended_at=T0 + 60,
    )
    got = r.get_attempt(conn, "A1")
    assert got.outcome is Outcome.TASK_FAIL and got.ended_at == T0 + 60
    assert got.pgid == 4242 and got.counts_as_failure and got.result_tree == "c" * 40
    assert r.attempt_usage(conn, "A1") == usage
    assert r.list_running_attempts(conn) == []
    # A second finish (watchdog after collector) does nothing.
    assert not r.finish_attempt(conn, "A1", outcome=Outcome.TIMEOUT_INFRA)
    assert r.get_attempt(conn, "A1").outcome is Outcome.TASK_FAIL
    r.insert_attempt(conn, make_attempt("A2"))
    assert [a.id for a in r.list_attempts_for_card(conn, "C00001")] == ["A1", "A2"]


def test_verdicts_and_patch_id_reuse(conn, base):
    r.insert_cards(conn, [make_card("C00001", base, simple_spec("a"))])
    r.insert_attempt(conn, make_attempt())

    def verdict(value, diversity=Diversity.CROSS_VENDOR, patch="p1"):
        return Verdict(
            card_id="C00001",
            attempt_id="A1",
            head_sha="h" * 40,
            patch_id=patch,
            diff_sha256="d" * 64,
            verifier_offering="agy.google_plan.default.high",
            served_model=None,
            diversity=diversity,
            rubric_version="default@abc",
            verdict=value,
            findings=(Finding(text="경계 조건 누락", path="src/a.py", severity="high"), Finding(text="x")),
            repro_tests=("tests/test_x.py::test_edge",),
        )

    v_fresh = verdict(VerdictValue.PASS, Diversity.SAME_MODEL_FRESH)
    vid = r.insert_verdict(conn, v_fresh, cost_usd=0.2, now=T0)
    assert vid == "V1"
    rec = r.latest_verdict_for_card(conn, "C00001")
    assert rec.verdict == v_fresh and rec.cost_usd == 0.2
    assert r.find_pass_by_patch_id(conn, "C00001", "p1") is None  # decision 3 not met
    assert r.find_pass_by_patch_id(conn, "C00001", "p1", merge_eligible=False).id == "V1"

    r.insert_verdict(conn, verdict(VerdictValue.PASS))
    assert r.find_pass_by_patch_id(conn, "C00001", "p1").id == "V2"
    assert r.find_pass_by_patch_id(conn, "C00001", "p2") is None

    r.insert_verdict(conn, verdict(VerdictValue.FAIL, patch="p3"))
    r.insert_verdict(conn, verdict(VerdictValue.PASS, patch="p3"))
    assert r.find_pass_by_patch_id(conn, "C00001", "p3") is None  # FAIL is pinned to the patch-id
    assert len(r.verdicts_by_patch_id(conn, "C00001", "p3")) == 2


def test_ledger_append(conn):
    r.ledger_append(conn, offering_id="o1", attempt_id="A1", tokens_in=3, tokens_out=4, usd_est=0.5, ts=T0)
    r.ledger_append(conn, offering_id="o1", attempt_id="A1", cache_write_tokens=7, duration_s=1.5, ts=T0 + 1)
    rows = r.ledger_for_attempt(conn, "A1")
    assert [(x["tokens_in"], x["cache_write_tokens"], x["duration_s"]) for x in rows] == [
        (3, 0, None),
        (0, 7, 1.5),
    ]


# ---------------------------------------------------------------------------
# merges


def test_merge_queue_and_two_phase_record(conn, base):
    r.insert_cards(conn, [make_card(f"C0000{i}", base, simple_spec(f"s{i}")) for i in (1, 2)])
    m1 = r.enqueue_merge(conn, "R1", "C00001", patch_id="p1", now=T0)
    m2 = r.enqueue_merge(conn, "R1", "C00002", now=T0 + 1)
    assert (m1, m2) == ("M1", "M2")
    assert [m.id for m in r.list_queued_merges(conn, "R1")] == ["M1", "M2"]

    with pytest.raises(ValueError, match="candidate_sha"):
        r.set_merge_status(conn, m1, MergeStatus.COMMITTING, candidate_sha="c" * 40)
    assert r.get_merge(conn, m1).status is MergeStatus.QUEUED

    rec = r.set_merge_status(
        conn, m1, MergeStatus.COMMITTING, candidate_sha="c" * 40, expected_old_sha="o" * 40, now=T0 + 2
    )
    assert rec.status is MergeStatus.COMMITTING and rec.patch_id == "p1"
    assert [m.id for m in r.get_committing(conn)] == ["M1"]
    assert [m.id for m in r.get_committing(conn, "R1")] == ["M1"]
    assert r.get_committing(conn, "R2") == []
    assert [m.id for m in r.list_queued_merges(conn, "R1")] == ["M2"]

    rec = r.set_merge_status(conn, m1, MergeStatus.MERGED, now=T0 + 3)
    assert rec.merged_at == T0 + 3 and rec.candidate_sha == "c" * 40 and rec.expected_old_sha == "o" * 40
    assert r.get_committing(conn) == []
    rec = r.set_merge_status(conn, m2, MergeStatus.CONFLICT, reason="merge-tree 충돌")
    assert rec.reason == "merge-tree 충돌" and rec.merged_at is None
    with pytest.raises(KeyError):
        r.set_merge_status(conn, "M9", MergeStatus.FAILED)


# ---------------------------------------------------------------------------
# offerings, limits


def offering(harness="claude", route="claude_plan", alias="default", effort="high", model="opus"):
    return Offering(
        id=Offering.make_id(harness, route, alias, effort),
        harness=harness,
        route=route,
        model_alias=alias,
        model=model,
        effort=effort,
        model_vendor="anthropic" if harness == "claude" else "google",
        limit_owner="anthropic:subscription" if harness == "claude" else "google:subscription",
    )


def test_offerings_upsert_keeps_disabled_and_marks_removed(conn):
    a, b = offering(), offering("agy", "google_plan", model="g")
    r.upsert_offerings(conn, [a, b], now=T0)
    assert [s.offering for s in r.list_offerings(conn)] == [a, b]
    r.disable_offering(conn, a.id, "auth_invalid")
    a2 = offering(model="opus-next")
    r.upsert_offerings(conn, [a2], now=T0 + 1)
    st = r.get_offering(conn, a.id)
    assert st.offering == a2 and st.disabled and st.disabled_reason == "auth_invalid" and st.in_config
    assert [s.offering.id for s in r.list_offerings(conn)] == [a.id]
    gone = r.get_offering(conn, b.id)
    assert not gone.in_config
    assert len(r.list_offerings(conn, include_removed=True)) == 2
    r.enable_offering(conn, a.id)
    assert not r.get_offering(conn, a.id).disabled
    with pytest.raises(KeyError):
        r.disable_offering(conn, "nope", "x")
    r.upsert_offerings(conn, [], now=T0 + 2)
    assert r.list_offerings(conn) == []


def test_offering_with_no_effort_round_trip(conn):
    o = offering(effort=None)
    assert o.id.endswith(".none")
    r.upsert_offerings(conn, [o])
    assert r.get_offering(conn, o.id).offering == o


def test_exhausted_until(conn):
    owner = "anthropic:subscription"
    assert r.exhausted_until(conn, owner) is None
    r.set_exhausted(conn, owner, "5h", T0 + 100, now=T0)
    r.set_exhausted(conn, owner, "week", T0 + 500, now=T0)
    assert r.exhausted_until(conn, owner) == T0 + 500
    assert r.exhausted_until(conn, owner, now=T0 + 400) == T0 + 500
    assert r.exhausted_until(conn, owner, now=T0 + 600) is None
    r.set_exhausted(conn, owner, "week", None)
    assert r.exhausted_until(conn, owner) == T0 + 100
    assert r.exhausted_until(conn, "google:subscription") is None


# ---------------------------------------------------------------------------
# stops, kv, snapshots, hosts


def test_stops(conn):
    s1 = r.add_stop(conn, r.StopScope.ALL, now=T0)
    assert r.add_stop(conn, r.StopScope.ALL) == s1  # already active
    s2 = r.add_stop(conn, r.StopScope.CARD, "C00001")
    r.add_stop(conn, r.StopScope.VENDOR, "google")
    assert [(s.scope, s.target) for s in r.active_stops(conn)] == [
        (r.StopScope.ALL, None),
        (r.StopScope.CARD, "C00001"),
        (r.StopScope.VENDOR, "google"),
    ]
    assert r.clear_stop(conn, r.StopScope.CARD, "C00001", now=T0 + 1) == 1
    assert r.clear_stop(conn, r.StopScope.CARD, "C00001") == 0
    assert s2 not in [s.id for s in r.active_stops(conn)]
    assert r.clear_stop(conn, "all") == 1
    assert [s.scope for s in r.active_stops(conn)] == [r.StopScope.VENDOR]
    with pytest.raises(ValueError):
        r.add_stop(conn, r.StopScope.ALL, "x")
    with pytest.raises(ValueError):
        r.add_stop(conn, r.StopScope.OFFERING)
    with pytest.raises(ValueError):
        r.add_stop(conn, "everything")


def test_kv(conn):
    assert r.kv_get(conn, "paused") is None
    assert r.kv_get(conn, "paused", False) is False
    r.kv_set(conn, "paused", True)
    r.kv_set(conn, "paused", {"by": "human", "n": 2})
    assert r.kv_get(conn, "paused") == {"by": "human", "n": 2}


def test_policy_snapshots(conn):
    assert r.latest_policy_snapshot(conn) is None
    r.insert_policy_snapshot(conn, "h1", {"policy.toml": "a"}, now=T0)
    sid = r.insert_policy_snapshot(conn, "h2", {"policy.toml": "b", "rubrics/default.md": "규칙"}, now=T0 + 1)
    snap = r.latest_policy_snapshot(conn)
    assert snap.id == sid and snap.hash == "h2" and snap.applied_at == T0 + 1
    assert snap.files == {"policy.toml": "b", "rubrics/default.md": "규칙"}


def test_hosts_and_samples(conn):
    r.upsert_hosts(
        conn, {"mac": {"kind": "mac", "enabled": True}, "d": {"kind": "docker_local", "enabled": False}}
    )
    assert [(h.id, h.enabled) for h in r.list_hosts(conn)] == [("mac", True), ("d", False)]
    r.upsert_hosts(conn, {"mac": {"kind": "mac", "enabled": True}})
    assert [h.id for h in r.list_hosts(conn)] == ["mac"]
    assert not r.list_hosts(conn, include_removed=True)[1].in_config
    assert r.latest_host_sample(conn, "mac") is None
    r.append_host_sample(conn, "mac", {"free_gib": 10}, ts=T0)
    r.append_host_sample(conn, "mac", {"free_gib": 8}, ts=T0 + 2)
    assert r.latest_host_sample(conn, "mac") == (T0 + 2, {"free_gib": 8})
