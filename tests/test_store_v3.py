"""DB schema 3 (code-enforcement round): migration from schema 2 and the new accessors."""

from __future__ import annotations

import sqlite3
from pathlib import Path
from typing import Any

import pytest

from orch import events
from orch import problem_codes as pc
from orch.human import render
from orch.human.protocol import Op
from orch.manager.schedule import ScheduleMixin
from orch.model import (
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    CheckOutcome,
    CheckPurpose,
    Diversity,
    Goal,
    GoalState,
    HoldFingerprint,
    HoldKind,
    NoticeKind,
    R2PreflightStage,
    Repo,
    RoleName,
    Size,
    Verdict,
    VerdictValue,
)
from orch.store import db as dbmod
from orch.store import repo as r
from orch.types import Outcome

T0 = 1_000_000.0
NEW_TABLES = (
    "card_retry lineage_strikes judge_problems check_results r2_places r2_images cred_meta notices"
).split()


@pytest.fixture
def conn(tmp_path: Path):
    c = dbmod.open_db(tmp_path / "orch.db")
    dbmod.migrate(c)
    yield c
    c.close()


def world(conn: dbmod.Connection, *, strikes: int = 0) -> tuple[str, str]:
    """Repo R1, goal G1, lineage L1, card C00001 (READY), attempt A1. Returns (card, attempt)."""
    r.insert_repo(conn, Repo(id="R1", source_path="/src/R1", canonical_path="/state/R1.git"), now=T0)
    r.insert_goal(conn, Goal(id="G1", repo_id="R1", prompt="p", state=GoalState.ACTIVE), now=T0)
    lid = r.create_lineage(conn, "R1", owns_paths=["src/a/**"], test_ids=["t1"], now=T0)
    spec = CardSpec(slug="a", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("src/a/**",))
    card = Card(id="C00001", goal_id="G1", repo_id="R1", lineage_id=lid, spec=spec, state=CardState.READY)
    r.insert_cards(conn, [card], now=T0)
    r.insert_attempt(
        conn,
        AttemptRecord(
            id="A1",
            card_id=card.id,
            lineage_id=lid,
            role=RoleName.CHORE,
            offering_id="claude.claude_plan.default.high",
            host_id="mac",
            base_sha="b" * 40,
            start_tree="s" * 40,
            started_at=T0,
        ),
    )
    for _ in range(strikes):
        r.add_strike(conn, lid, now=T0)
    return card.id, "A1"


def schema_2_db(path: Path) -> dbmod.Connection:
    """A DB as the program before schema 3 left it, with a held card, two strikes, an
    attempt and a verdict."""
    c = dbmod.open_db(path)
    for script in dbmod.MIGRATIONS[:2]:
        for stmt in dbmod._statements(script):
            c.execute(stmt)
    c.execute("PRAGMA user_version = 2")
    c.execute("INSERT INTO repos VALUES ('R1', '/src/R1', '/state/R1.git', 'main', NULL, NULL, 0)")
    c.execute("INSERT INTO goals VALUES ('G1', 'R1', 'p', 'active', NULL, '[]', 0, 0)")
    c.execute(
        "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, strikes, created_at, updated_at) "
        "VALUES ('L1', 'R1', '[]', '[]', 2, 0, 7)"
    )
    spec = CardSpec(slug="a", kind=CardKind.CHORE, title="t", instructions="i")
    c.execute(
        "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, hold_reason, "
        "created_at, updated_at) "
        "VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'chore', ?, 'held', 'blocked: x', 0, 0)",
        (r.spec_to_json(spec),),
    )
    c.execute(
        "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, "
        "started_at) VALUES ('A1', 'C00001', 'L1', 'chore', 'o', 'mac', 'b', 's', 0)"
    )
    c.execute(
        "INSERT INTO verdicts(id, card_id, attempt_id, head_sha, patch_id, diff_sha256, verifier_offering, "
        "served_model, diversity, rubric_version, verdict, findings, repro_tests, cost_usd, created_at, "
        "content_id) VALUES ('V1', 'C00001', 'A1', 'h', 'p', 'd', 'o', NULL, 'cross_vendor', 'r1', 'FAIL', "
        "'[]', '[]', NULL, 0, 'c1:x')"
    )
    return c


# --------------------------------------------------------------------------- migration


def test_fresh_db_has_schema_3_tables_and_columns(conn) -> None:
    assert dbmod.user_version(conn) == dbmod.SCHEMA_VERSION == 3
    tables = {row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
    assert set(NEW_TABLES) <= tables
    cols = {row[1] for row in conn.execute("PRAGMA table_info(cards)")}
    assert {"hold_kind", "hold_fingerprint", "hold_facts"} <= cols
    cols = {row[1] for row in conn.execute("PRAGMA table_info(attempts)")}
    assert {"content_id", "size_actual", "scope_facts", "agy_429_quota_left", "end_mark"} <= cols


def test_schema_2_db_upgrades_in_place_and_keeps_its_data(tmp_path: Path) -> None:
    c = schema_2_db(tmp_path / "orch.db")
    assert dbmod.migrate(c) == 3
    before = c.execute("SELECT sql FROM sqlite_master ORDER BY name").fetchall()
    assert dbmod.migrate(c) == 3  # idempotent
    assert c.execute("SELECT sql FROM sqlite_master ORDER BY name").fetchall() == before

    card = r.get_card(c, "C00001")
    assert card is not None and card.state is CardState.HELD and card.hold_kind is None
    hold = r.card_hold(c, "C00001")
    assert hold == r.CardHold(card_id="C00001", reason="blocked: x", kind=None, fingerprint=None, facts=None)
    att = r.get_attempt(c, "A1")
    assert att is not None and att.content_id is None and att.size_actual is None
    assert r.get_scope_facts(c, "A1") is None and r.get_attempt_end_mark(c, "A1") is None
    assert [v.id for v in r.lineage_fails_by_patch_id(c, "C00001", "", content_id="c1:x")] == ["V1"]

    # Old strike counts become rows of unknown cards, so the counter equals the open rows.
    rows = r.open_strikes(c, "L1")
    assert [(s.card_id, s.created_at) for s in rows] == [(None, 7.0), (None, 7.0)]
    assert r.add_strike(c, "L1", card_id="C00001", test_ids=["t1"], now=T0) == 3
    assert [s.card_id for s in r.open_strikes(c, "L1")] == [None, None, "C00001"]
    r.reset_strikes(c, "L1", now=T0)
    lin = r.get_lineage(c, "L1")
    assert lin is not None and lin.strikes == 0 and r.open_strikes(c, "L1") == []
    c.close()


def test_read_only_reader_on_a_schema_2_db(tmp_path: Path) -> None:
    """The CLI may open the DB before the manager migrated it: nothing new trips it up."""
    schema_2_db(tmp_path / "orch.db").close()
    ro = dbmod.open_db(tmp_path / "orch.db", readonly=True)
    card = r.get_card(ro, "C00001")
    assert card is not None and card.hold_kind is None
    assert r.card_hold(ro, "C00001") is not None
    att = r.get_attempt(ro, "A1")
    assert att is not None and att.content_id is None
    assert r.list_notices(ro) == []
    assert r.get_cred_meta(ro, "claude-setup-token") is None
    assert r.list_r2_places(ro) == [] and r.get_r2_place(ro, "vm") is None
    view = render.load_top_view(ro, now=T0)
    assert view.notices == ()
    ro.close()


# --------------------------------------------------------------------------- holds


def test_hold_kind_fingerprint_and_facts_round_trip_and_clear_on_unhold(conn) -> None:
    cid, _ = world(conn)
    card = r.get_card(conn, cid)
    assert card is not None
    fp = HoldFingerprint(
        spec_sha256=r.card_spec_sha256(card.spec),
        base_tree="t" * 40,
        policy_hash="ph",
        r2_images=(("vm", "sha256:1"),),
    )
    facts = {"check_report": "ok", "test_ids": ["t1"]}
    assert r.hold_card(
        conn, cid, "카드 문제", kind=HoldKind.CARD_PROBLEM, fingerprint=fp, facts=facts, now=T0
    )
    held = r.get_card(conn, cid)
    assert held is not None and held.hold_kind is HoldKind.CARD_PROBLEM
    hold = r.card_hold(conn, cid)
    assert hold is not None and hold.kind is HoldKind.CARD_PROBLEM
    assert hold.fingerprint == fp and hold.facts == facts and hold.reason == "카드 문제"

    assert r.unhold_card(conn, cid, now=T0)
    back = r.get_card(conn, cid)
    assert back is not None and back.hold_kind is None and back.hold_reason is None
    assert r.card_hold(conn, cid) is None  # not HELD
    row = conn.execute("SELECT hold_fingerprint, hold_facts FROM cards WHERE id = ?", (cid,)).fetchone()
    assert tuple(row) == (None, None)

    # A hold without a kind keeps the old behaviour (NULL kind).
    assert r.hold_card(conn, cid, "x", now=T0)
    hold = r.card_hold(conn, cid)
    assert hold is not None and hold.kind is None and hold.fingerprint is None


def test_fingerprint_changed_names_the_differing_fields() -> None:
    a = HoldFingerprint(spec_sha256="s", base_tree="t1", policy_hash="p")
    assert a.changed(a) == ()
    b = HoldFingerprint(spec_sha256="s", base_tree="t2", policy_hash="q", r2_images=(("vm", "i"),))
    assert a.changed(b) == ("base_tree", "policy_hash", "r2_images")
    assert r.fingerprint_from_dict({"nope": 1}) is None
    assert r.fingerprint_from_dict(r._fingerprint_to_dict(b)) == b


def test_fingerprint_r2_images_compare_in_any_order(conn) -> None:
    """A writer may list the places in any order: the stored and the new one still match."""
    cid, _ = world(conn)
    a = HoldFingerprint(
        spec_sha256="s", base_tree="t", policy_hash="p", r2_images=[("vm2", "i2"), ("vm", "i1"), ("vm", "i1")]
    )
    b = HoldFingerprint(
        spec_sha256="s", base_tree="t", policy_hash="p", r2_images=(("vm", "i1"), ("vm2", "i2"))
    )
    assert a == b and a.r2_images == (("vm", "i1"), ("vm2", "i2")) and a.changed(b) == ()
    assert r.hold_card(conn, cid, "카드 문제", kind=HoldKind.CARD_PROBLEM, fingerprint=a, now=T0)
    hold = r.card_hold(conn, cid)
    assert hold is not None and hold.fingerprint is not None and hold.fingerprint.changed(b) == ()


def test_spec_sha256_follows_the_card_file() -> None:
    s1 = CardSpec(slug="a", kind=CardKind.CHORE, title="t", instructions="i")
    s2 = CardSpec(slug="a", kind=CardKind.CHORE, title="t", instructions="i2")
    assert r.card_spec_sha256(s1) == r.card_spec_sha256(s1) != r.card_spec_sha256(s2)


class _Mini(ScheduleMixin):
    """Just what ``hold_one`` uses of the manager."""

    def __init__(self, conn: dbmod.Connection) -> None:
        self.conn = conn

    def now(self) -> float:
        return T0

    def emit(self, kind: Any, level: Any, *, subjects: Any = None, payload: Any = None) -> str:
        subj = {k: v for k, v in (subjects or {}).items() if v}
        return events.emit(self.conn, kind, level, subject_ids=subj, payload=payload, now=T0)

    card_subjects = staticmethod(lambda card, **more: {"card": card.id, "lineage": card.lineage_id, **more})


def test_hold_one_stores_the_kind_and_names_it_in_the_event(conn) -> None:
    cid, aid = world(conn)
    card = r.get_card(conn, cid)
    assert card is not None
    m = _Mini(conn)
    assert m.hold_one(card, "blocked: x", kind=HoldKind.BLOCKED, facts={"check_report": "통과"}, attempt=aid)
    hold = r.card_hold(conn, cid)
    assert hold is not None and hold.kind is HoldKind.BLOCKED and hold.facts == {"check_report": "통과"}
    ev = events.list_events(conn)[-1]
    assert ev.kind is events.Kind.HELD and ev.payload == {"reason": "blocked: x", "kind": "blocked"}
    assert ev.subject_ids["attempt"] == aid
    # Without a kind the event stays as before.
    r.unhold_card(conn, cid, now=T0)
    card = r.get_card(conn, cid)
    assert card is not None and m.hold_one(card, "y")
    assert events.list_events(conn)[-1].payload == {"reason": "y"}


# --------------------------------------------------------------------------- strikes


def test_strikes_record_who_got_them_and_clear_together(conn) -> None:
    cid, aid = world(conn)
    lid = r.get_card(conn, cid).lineage_id  # type: ignore[union-attr]
    assert (
        r.add_strike(conn, lid, card_id=cid, test_ids=("t1", "t2"), attempt_id=aid, reason="x", now=T0) == 1
    )
    assert r.add_strike(conn, lid, now=T0 + 1) == 2  # old call shape: card unknown
    rows = r.open_strikes(conn, lid)
    assert [(s.card_id, s.test_ids, s.attempt_id, s.reason) for s in rows] == [
        (cid, ("t1", "t2"), aid, "x"),
        (None, (), None, None),
    ]
    r.hold_lineage(conn, lid, "3연속", now=T0)
    r.unhold_lineage(conn, lid, now=T0 + 2)
    assert r.open_strikes(conn, lid) == []
    cleared = conn.execute("SELECT COUNT(*) FROM lineage_strikes WHERE cleared_at = ?", (T0 + 2,)).fetchone()
    assert cleared[0] == 2
    with pytest.raises(KeyError):
        r.add_strike(conn, "L99", card_id=cid, now=T0)
    assert conn.execute("SELECT COUNT(*) FROM lineage_strikes").fetchone()[0] == 2


# --------------------------------------------------------------------------- attempts


def test_attempt_content_id_and_size(conn) -> None:
    _, aid = world(conn)
    r.set_attempt_content_id(conn, aid, "c1:abc")
    r.set_attempt_size(conn, aid, Size.STANDARD)
    att = r.get_attempt(conn, aid)
    assert att is not None and att.content_id == "c1:abc" and att.size_actual is Size.STANDARD
    r.set_attempt_content_id(conn, aid, "")
    att = r.get_attempt(conn, aid)
    assert att is not None and att.content_id is None
    with pytest.raises(KeyError):
        r.set_attempt_size(conn, "A99", Size.SMALL)


def test_scope_facts_report_each_pair_once(conn) -> None:
    _, aid = world(conn)
    new = r.update_scope_facts(
        conn, aid, tree="t1", violations=[("owns", "x.py"), ("protected", "conftest.py")]
    )
    assert new == (("owns", "x.py"), ("protected", "conftest.py"))
    new = r.update_scope_facts(conn, aid, tree="t2", violations=[("owns", "x.py"), ("owns", "y.py")], now=T0)
    assert new == (("owns", "y.py"),)
    facts = r.get_scope_facts(conn, aid)
    assert facts is not None and facts.tree == "t2" and facts.at == T0
    assert facts.violations == (("owns", "x.py"), ("owns", "y.py"))
    assert facts.seen == (("owns", "x.py"), ("owns", "y.py"), ("protected", "conftest.py"))
    # A pair that went away and came back is not new.
    r.update_scope_facts(conn, aid, tree="t3", violations=[])
    assert r.update_scope_facts(conn, aid, tree="t4", violations=[("protected", "conftest.py")]) == ()


def test_scope_facts_stay_bounded_whatever_a_worker_leaves(conn) -> None:
    """DN-03: a snapshot with many stray paths stores SCOPE_FACTS_MAX pairs and the count;
    past SCOPE_SEEN_MAX remembered pairs nothing is new (bounded row, bounded events)."""
    _, aid = world(conn)
    many = [("outside_owns", f"out/x{i:06d}") for i in range(5000)]
    new = r.update_scope_facts(conn, aid, tree="t1", violations=many, total=200_000)
    facts = r.get_scope_facts(conn, aid)
    assert facts is not None and len(facts.violations) == r.SCOPE_FACTS_MAX
    assert facts.violations_total == 200_000 and len(new) == r.SCOPE_FACTS_MAX
    for i in range(1, 30):
        batch = [("outside_owns", f"out/y{i:03d}-{j:04d}") for j in range(r.SCOPE_FACTS_MAX)]
        r.update_scope_facts(conn, aid, tree=f"t{i + 1}", violations=batch)
    facts = r.get_scope_facts(conn, aid)
    assert facts is not None and len(facts.seen) == r.SCOPE_SEEN_MAX
    assert r.update_scope_facts(conn, aid, tree="tz", violations=[("protected", "conftest.py")]) == ()
    row = conn.execute("SELECT length(scope_facts) FROM attempts WHERE id = ?", (aid,)).fetchone()[0]
    assert row < 200_000


def test_end_mark_round_trip_and_incomplete_marks_are_ignored(conn) -> None:
    _, aid = world(conn)
    mark = r.AttemptEndMark(
        outcome=Outcome.SUCCEEDED,
        reason=None,
        counts_as_failure=False,
        worker_status="done",
        blocked_reason=None,
        leaked=False,
        result_tree="r" * 40,
        changed=True,
        claims={"done": "d", "remaining": "", "caution": "", "ruled_out": []},
        at=T0,
    )
    r.set_attempt_end_mark(conn, aid, mark)
    assert r.get_attempt_end_mark(conn, aid) == mark
    conn.execute("UPDATE attempts SET end_mark = ? WHERE id = ?", ('{"outcome": "succeeded"}', aid))
    assert r.get_attempt_end_mark(conn, aid) is None
    conn.execute("UPDATE attempts SET end_mark = ? WHERE id = ?", ("not json", aid))
    assert r.get_attempt_end_mark(conn, aid) is None


def test_agy_429_count_covers_attempts_and_judge_runs(conn) -> None:
    cid, aid = world(conn)
    assert r.agy_429_quota_left_count(conn, cid) == 0
    r.set_attempt_agy_429(conn, aid, True)
    assert r.agy_429_quota_left_count(conn, cid) == 1
    assert r.agy_429_quota_left_count(conn, cid, before_attempt=aid) == 0
    r.record_judge_problem(
        conn,
        card_id=cid,
        attempt_id=aid,
        offering_id="agy.google_plan.default.none",
        code=pc.JUDGE_AGY_429_QUOTA_LEFT,
    )
    assert r.agy_429_quota_left_count(conn, cid) == 2
    r.set_attempt_agy_429(conn, aid, False)  # quota spent: not a content block
    assert r.agy_429_quota_left_count(conn, cid) == 1


# --------------------------------------------------------------------------- retry state


def test_card_retry_round_trip_trim_and_clear(conn) -> None:
    cid, _ = world(conn)
    assert r.get_card_retry(conn, cid) is None
    r.save_card_retry(
        conn,
        cid,
        blocked_vendors=["google"],
        avoid={"o1"},
        not_before=T0 + 60,
        judge_excluded={"v1": T0 + 900, "v2": T0 - 1},
        now=T0,
    )
    rec = r.get_card_retry(conn, cid)
    assert rec is not None and rec.blocked_vendors == {"google"} and rec.avoid == {"o1"}
    assert rec.not_before == T0 + 60 and rec.judge_excluded == {"v1": T0 + 900, "v2": T0 - 1}
    live = rec.live(T0 + 61)
    assert live.not_before == 0.0 and live.judge_excluded == {"v1": T0 + 900}
    assert live.blocked_vendors == {"google"}  # never expires
    assert [x.card_id for x in r.list_card_retries(conn)] == [cid]
    r.save_card_retry(conn, cid)  # all empty: the row goes
    assert r.get_card_retry(conn, cid) is None
    r.save_card_retry(conn, cid, blocked_vendors=["google"])
    assert r.clear_card_retry(conn, cid) and not r.clear_card_retry(conn, cid)


# --------------------------------------------------------------------------- judge problems


def test_judge_problems_by_verdict_offering_and_candidate(conn) -> None:
    cid, aid = world(conn)
    vid = r.insert_verdict(
        conn,
        Verdict(
            card_id=cid,
            attempt_id=aid,
            head_sha="h",
            patch_id="p",
            diff_sha256="d",
            verifier_offering="v1",
            served_model=None,
            diversity=Diversity.CROSS_VENDOR,
            rubric_version="r1",
            verdict=VerdictValue.PASS,
        ),
        now=T0,
    )
    r.record_judge_problem(
        conn, card_id=cid, attempt_id=aid, offering_id="v1", code=pc.JUDGE_PASS_WITH_HIGH, verdict_id=vid
    )
    r.record_judge_problem(conn, card_id=cid, attempt_id=aid, offering_id="v1", code=pc.JUDGE_DIFF_UNREAD)
    r.record_judge_problem(
        conn,
        card_id=cid,
        attempt_id=aid,
        offering_id="v2",
        code=pc.JUDGE_DIFF_UNREAD,
        candidate_sha="c" * 40,
        detail="x" * 900,
    )
    assert r.count_judge_problems(conn, card_id=cid, code=pc.JUDGE_DIFF_UNREAD) == 2
    assert r.count_judge_problems(conn, attempt_id=aid, code=pc.JUDGE_DIFF_UNREAD, candidate_sha=None) == 1
    assert r.count_judge_problems(conn, code=pc.JUDGE_DIFF_UNREAD, candidate_sha="c" * 40) == 1
    assert [p.code for p in r.list_judge_problems(conn, verdict_id=vid)] == [pc.JUDGE_PASS_WITH_HIGH]
    assert r.count_judge_problems(conn, offering_id="v1") == 2
    last = r.list_judge_problems(conn, offering_id="v2")[0]
    assert last.detail is not None and len(last.detail) == 500 and last.verdict_id is None
    with pytest.raises(ValueError, match="unknown problem code"):
        r.record_judge_problem(conn, card_id=cid, attempt_id=aid, offering_id="v1", code="made_up")


# --------------------------------------------------------------------------- check results


def test_check_results_keyed_by_trees_and_config(conn) -> None:
    world(conn)
    key = r.check_config_key({"full_test": ["pytest"], "image": "sha256:1"})
    assert key == r.check_config_key({"image": "sha256:1", "full_test": ["pytest"]})  # order-free
    assert key != r.check_config_key({"image": "sha256:2", "full_test": ["pytest"]})
    first = r.put_check_result(
        conn,
        repo_id="R1",
        purpose=CheckPurpose.ATTEMPT,
        from_tree="s",
        tree="t",
        config_key=key,
        outcome=CheckOutcome.PASS,
        report={"stage": "done"},
        attempt_id="A1",
        now=T0,
    )
    got = r.get_check_result(
        conn, repo_id="R1", purpose=CheckPurpose.ATTEMPT, from_tree="s", tree="t", config_key=key
    )
    assert got is not None and got.outcome is CheckOutcome.PASS and got.report == {"stage": "done"}
    assert (
        r.get_check_result(conn, repo_id="R1", purpose=CheckPurpose.ATTEMPT, tree="t", config_key=key) is None
    )
    again = r.put_check_result(
        conn,
        repo_id="R1",
        purpose=CheckPurpose.ATTEMPT,
        from_tree="s",
        tree="t",
        config_key=key,
        outcome=CheckOutcome.FAIL,
        now=T0 + 5,
    )
    assert again == first  # same key: replaced, not added
    got = r.get_check_result(
        conn, repo_id="R1", purpose=CheckPurpose.ATTEMPT, from_tree="s", tree="t", config_key=key
    )
    assert got is not None and got.outcome is CheckOutcome.FAIL and got.checked_at == T0 + 5

    for i, outcome in enumerate((CheckOutcome.PASS, CheckOutcome.COLLECT_ERROR)):
        r.put_check_result(
            conn,
            repo_id="R1",
            purpose=CheckPurpose.BASELINE,
            tree=f"main{i}",
            config_key=key,
            outcome=outcome,
            now=T0 + 10 + i,
        )
    base = r.latest_check_result(conn, "R1", CheckPurpose.BASELINE)
    assert base is not None and base.tree == "main1" and base.outcome is CheckOutcome.COLLECT_ERROR
    assert base.from_tree == ""
    base0 = r.latest_check_result(conn, "R1", CheckPurpose.BASELINE, tree="main0")
    assert base0 is not None and base0.outcome is CheckOutcome.PASS
    assert r.prune_check_results(conn, older_than=T0 + 11) == 2
    assert r.latest_check_result(conn, "R1", CheckPurpose.ATTEMPT) is None


# --------------------------------------------------------------------------- R2 places and images


def test_r2_preflight_and_breaker(conn) -> None:
    assert r.get_r2_place(conn, "vm") is None
    p = r.record_r2_preflight(
        conn, "vm", ok=False, image_id="sha256:1", stage=R2PreflightStage.TOOLS, detail="pytest 없음", now=T0
    )
    assert (p.preflight_ok, p.preflight_stage, p.image_id, p.down) == (
        False,
        R2PreflightStage.TOOLS,
        "sha256:1",
        False,
    )
    p = r.record_r2_preflight(conn, "vm", ok=True, now=T0 + 1)
    assert p.preflight_ok and p.preflight_stage is None and p.image_id == "sha256:1"  # image kept

    assert r.note_r2_failure(conn, "vm", "C00001", window_s=600, now=T0) == 1
    assert r.note_r2_failure(conn, "vm", "C00001", window_s=600, now=T0 + 10) == 1  # same card
    assert r.note_r2_failure(conn, "vm", "C00002", window_s=600, now=T0 + 20) == 2
    assert r.note_r2_failure(conn, "vm", "C00003", window_s=600, now=T0 + 610) == 2  # C00001 aged out

    assert r.set_r2_down(conn, "vm", "인프라 실패 2건", next_probe_at=T0 + 760, now=T0 + 700)
    assert not r.set_r2_down(conn, "vm", "다시 실패", next_probe_at=T0 + 900, now=T0 + 760)
    p = r.get_r2_place(conn, "vm")
    assert p is not None and p.down and p.down_since == T0 + 700 and p.probe_n == 1
    assert p.down_reason == "다시 실패" and p.next_probe_at == T0 + 900
    assert r.set_r2_up(conn, "vm", now=T0 + 900)
    assert not r.set_r2_up(conn, "vm", now=T0 + 901)
    p = r.get_r2_place(conn, "vm")
    assert p is not None and not p.down and p.failures == () and p.probe_n == 0
    assert [x.host_id for x in r.list_r2_places(conn)] == ["vm"]


def test_image_shadow_names_never_shrink_and_tools(conn) -> None:
    assert r.get_r2_image(conn, "sha256:1") is None
    assert r.merge_image_shadow_names(conn, "sha256:1", ["json", "os"], now=T0) == ("json", "os")
    assert r.merge_image_shadow_names(conn, "sha256:1", ["yaml"], now=T0 + 1) == ("json", "os", "yaml")
    r.set_image_tools(conn, "sha256:1", {"python3": True, "pytest": False}, now=T0 + 2)
    img = r.get_r2_image(conn, "sha256:1")
    assert img is not None and img.shadow_names == ("json", "os", "yaml") and img.shadow_probed_at == T0 + 1
    assert img.tools == {"python3": True, "pytest": False} and img.tools_checked_at == T0 + 2


# --------------------------------------------------------------------------- credentials


def test_cred_meta_never_holds_the_secret(conn) -> None:
    kind = "claude-setup-token"
    m = r.record_cred_added(conn, kind, now=T0)
    assert (m.added_at, m.issued_at) == (T0, T0)
    m = r.record_cred_added(conn, kind, added_at=T0 + 5, issued_at=T0 - 86400, now=T0 + 5)
    assert (m.added_at, m.issued_at) == (T0 + 5, T0 - 86400)
    other = r.set_cred_issued(conn, "other-kind", T0 - 10, now=T0)  # token from before: age asked once
    assert other.added_at is None and other.issued_at == T0 - 10
    cols = {row[1] for row in conn.execute("PRAGMA table_info(cred_meta)")}
    assert cols == {"kind", "added_at", "issued_at", "updated_at"}


# --------------------------------------------------------------------------- notices


def test_notices_set_change_order_and_clear(conn) -> None:
    k1 = r.notice_key(NoticeKind.R2_PLACE_DOWN, "vm")
    assert k1 == "r2_place_down:vm"
    assert r.set_notice(
        conn, k1, kind=NoticeKind.R2_PLACE_DOWN, text_ko="장소 vm 내려감", target_id="vm", now=T0
    )
    assert not r.set_notice(conn, k1, kind=NoticeKind.R2_PLACE_DOWN, text_ko="장소 vm 내려감", target_id="vm")
    assert r.set_notice(
        conn, k1, kind=NoticeKind.R2_PLACE_DOWN, text_ko="장소 vm 다시 내려감", target_id="vm"
    )
    k2 = r.notice_key(NoticeKind.TOKEN_AGE)
    r.set_notice(conn, k2, kind=NoticeKind.TOKEN_AGE, text_ko="토큰 만료 임박", level="high", now=T0 + 1)
    k3 = r.notice_key(NoticeKind.SOURCE_AHEAD, "R1")
    r.set_notice(
        conn, k3, kind=NoticeKind.SOURCE_AHEAD, text_ko="원래 저장소가 앞섬", level="info", now=T0 - 1
    )
    assert [n.key for n in r.list_notices(conn)] == [k2, k1, k3]  # level first, then age
    n1 = r.get_notice(conn, k1)
    assert n1 is not None and n1.created_at == T0 and n1.text_ko == "장소 vm 다시 내려감"
    with pytest.raises(ValueError):
        r.set_notice(conn, "x", kind=NoticeKind.TOKEN_AGE, text_ko="x", level="urgent")
    with pytest.raises(ValueError):
        r.clear_notices(conn)
    assert r.clear_notices(conn, prefix="r2_place_down:") == 1
    assert r.clear_notice(conn, k2) and not r.clear_notice(conn, k2)
    assert r.clear_notices(conn, kind=NoticeKind.SOURCE_AHEAD) == 1
    assert r.list_notices(conn) == []


def test_notice_text_is_cut_when_stored(conn) -> None:
    """Every notice rides in the board view, which must fit one protocol message."""
    k = r.notice_key(NoticeKind.SOURCE_AHEAD, "R1")
    long = "가" * (r.NOTICE_TEXT_STORE_MAX + 50)
    assert r.set_notice(conn, k, kind=NoticeKind.SOURCE_AHEAD, text_ko=long, now=T0)
    n = r.get_notice(conn, k)
    assert n is not None and n.text_ko == long[: r.NOTICE_TEXT_STORE_MAX]
    assert not r.set_notice(conn, k, kind=NoticeKind.SOURCE_AHEAD, text_ko=long)  # unchanged


def test_notices_become_todo_rows(conn) -> None:
    r.set_notice(
        conn,
        r.notice_key(NoticeKind.R2_PREFLIGHT, "vm"),
        kind=NoticeKind.R2_PREFLIGHT,
        text_ko="R2 장소 vm 사전 점검 실패: tools 단계",
        target_id="vm",
        now=T0,
    )
    r.set_notice(
        conn,
        "made-up-op",
        kind=NoticeKind.NO_CROSS_VERIFIER,
        text_ko="교차 판정자 없음",
        op="not_an_op",
        args={"x": 1},
        now=T0,
    )
    r.set_notice(
        conn,
        "with-op",
        kind=NoticeKind.TOKEN_MISSING,
        text_ko="토큰 다시 넣기",
        op=Op.POLICY_APPLY.value,
        args={"a": 1},
        now=T0 + 1,
    )
    view = render.load_top_view(conn, now=T0)
    # Same level: oldest first, then by key.
    assert [n.key for n in view.notices] == ["made-up-op", "setup_r2_preflight:vm", "with-op"]
    assert render.TopView.from_dict(view.to_dict()) == view
    rows = [t for t in render.todo_items(view) if t.kind in {k.value for k in NoticeKind}]
    assert [(t.kind, t.target_id, t.op, t.args) for t in rows] == [
        ("no_cross_verifier", None, None, {}),  # an unknown op is dropped with its args
        ("setup_r2_preflight", "vm", None, {}),
        ("token_missing", None, Op.POLICY_APPLY.value, {"a": 1}),
    ]
    assert rows[1].label_ko == "R2 장소 vm 사전 점검 실패: tools 단계"


def test_unknown_notice_kind_from_a_newer_program_is_skipped(conn) -> None:
    conn.execute(
        "INSERT INTO notices(key, kind, level, text_ko, created_at, updated_at) "
        "VALUES ('k', 'future', 'warn', 't', 0, 0)"
    )
    assert r.list_notices(conn) == []


def test_old_db_row_raises_nothing_on_unknown_enum_values(conn) -> None:
    """A newer program's hold kind or size reads as unknown, not as an error."""
    cid, aid = world(conn)
    conn.execute("UPDATE cards SET hold_kind = 'future' WHERE id = ?", (cid,))
    conn.execute("UPDATE attempts SET size_actual = 'huge' WHERE id = ?", (aid,))
    card = r.get_card(conn, cid)
    att = r.get_attempt(conn, aid)
    assert card is not None and card.hold_kind is None and att is not None and att.size_actual is None


def test_migration_v3_statements_are_single_statements() -> None:
    stmts = dbmod._statements(dbmod.MIGRATIONS[2])
    assert all(sqlite3.complete_statement(s) for s in stmts)
    assert sum(s.startswith("CREATE TABLE") for s in stmts) == len(NEW_TABLES)


def test_every_hold_site_names_its_kind() -> None:
    """Code enforcement: a card is never held without a HoldKind (DB schema 3). A new hold
    site passes ``kind=`` (``hold_one``, ``store.hold_card``) or ``hold_kind=``
    (``_merge_failed(..., hold=True)``)."""
    import ast

    root = Path(__file__).resolve().parents[1] / "src" / "orch"
    missing: list[str] = []
    for path in sorted(root.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            fn = node.func
            name = fn.attr if isinstance(fn, ast.Attribute) else fn.id if isinstance(fn, ast.Name) else ""
            kws = {k.arg for k in node.keywords}
            if name in ("hold_one", "hold_card") and "kind" not in kws:
                missing.append(f"{path.relative_to(root)}:{node.lineno}")
            hold = any(
                k.arg == "hold" and isinstance(k.value, ast.Constant) and k.value.value is True
                for k in node.keywords
            )
            if name == "_merge_failed" and hold and "hold_kind" not in kws:
                missing.append(f"{path.relative_to(root)}:{node.lineno}")
    assert not missing, f"hold without a kind: {missing}"
