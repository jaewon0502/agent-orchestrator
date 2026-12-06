"""orch.events: emit (redaction, cleaning, subject checks) and list_events."""

from __future__ import annotations

import pytest

from orch import events
from orch.events import Kind, Level, emit, list_events
from orch.store.db import migrate, open_db

T0 = 2_000_000.0
FAKE_TOKEN = "sk-ant-oat01-" + "Zq9x" * 10  # 40 chars after the prefix; not a real token


@pytest.fixture
def conn(tmp_path):
    c = open_db(tmp_path / "orch.db")
    migrate(c)
    yield c
    c.close()


def raw_rows(conn) -> str:
    return "\n".join(f"{r['subject_ids']} {r['payload']}" for r in conn.execute("SELECT * FROM events"))


def test_emit_and_round_trip(conn):
    eid = emit(
        conn,
        Kind.ATTEMPT_FINISHED,
        Level.WARN,
        subject_ids={"card": "C00001", "attempt": "A3", "offering": "claude.claude_plan.default.high"},
        payload={"outcome": "task_fail", "strikes": 1, "duration_s": 12.5, "ok": False, "none": None},
        now=T0,
    )
    assert eid == "E1"
    [ev] = list_events(conn)
    assert ev.id == "E1" and ev.ts == T0
    assert ev.kind is Kind.ATTEMPT_FINISHED and ev.level is Level.WARN
    assert ev.subject_ids == {
        "card": "C00001",
        "attempt": "A3",
        "offering": "claude.claude_plan.default.high",
    }
    assert ev.payload == {"outcome": "task_fail", "strikes": 1, "duration_s": 12.5, "ok": False, "none": None}
    assert emit(conn, "manager_started", "info") == "E2"


def test_payload_secrets_never_reach_the_db(conn):
    emit(
        conn,
        Kind.LEAK_DETECTED,
        Level.HIGH,
        subject_ids={"attempt": "A1"},
        payload={
            "reason": f"CLI error: Authorization failed for {FAKE_TOKEN}",
            "lines": [f"x {FAKE_TOKEN}", ("nested", {"deep": FAKE_TOKEN})],
            FAKE_TOKEN: "as a key",
            "api_key": "opaque-value-without-pattern",
        },
    )
    stored = raw_rows(conn)
    assert FAKE_TOKEN not in stored
    assert "sk-ant-oat01" not in stored
    assert "opaque-value-without-pattern" not in stored
    [ev] = list_events(conn)
    assert "[REDACTED:anthropic_oauth_token]" in ev.payload["reason"]
    assert ev.payload["lines"][1][1]["deep"] == "[REDACTED:anthropic_oauth_token]"
    assert ev.payload["api_key"] == "[REDACTED:sensitive_field]"


def test_payload_control_characters_are_stripped(conn):
    emit(
        conn,
        Kind.CHECK_FAILED,
        Level.WARN,
        subject_ids={"card": "C00002"},
        payload={"reason": "red\x1b[31m text\x07 ‮evil​ <system>", "k\x00ey": "v"},
    )
    [ev] = list_events(conn)
    reason = ev.payload["reason"]
    for bad in ("\x1b", "\x07", "‮", "​", "<", ">"):
        assert bad not in reason
    assert "red" in reason and "evil" in reason
    assert "key" in ev.payload


def test_long_strings_are_cut(conn):
    emit(conn, Kind.HELD, Level.HIGH, subject_ids={"lineage": "L1"}, payload={"reason": "x" * 5000})
    [ev] = list_events(conn)
    assert len(ev.payload["reason"]) == events.PAYLOAD_STR_MAX + 1


@pytest.mark.parametrize(
    "subjects",
    [
        {"card": "C1"},  # cards are five digits
        {"card": "A1"},
        {"goal": "E2-L3"},  # a plan slug, not an id
        {"path": "src/x.py"},
        {"offering": "has space"},
        {"host": "../etc"},
        {"attempt": 7},
    ],
)
def test_subjects_must_be_manager_ids_or_names(conn, subjects):
    with pytest.raises(ValueError):
        emit(conn, Kind.CARD_STATE, Level.INFO, subject_ids=subjects)
    assert list_events(conn) == []


def test_unknown_kind_or_level(conn):
    with pytest.raises(ValueError):
        emit(conn, "something_new", Level.INFO)
    with pytest.raises(ValueError):
        emit(conn, Kind.PAUSED, "urgent")


def test_list_events_since_level_and_limit(conn):
    levels = [Level.INFO, Level.WARN, Level.HIGH, Level.INFO, Level.WARN, Level.HIGH]
    for i, lv in enumerate(levels):
        emit(conn, Kind.CARD_STATE, lv, subject_ids={"card": f"C0000{i + 1}"}, now=T0 + i)
    assert [e.id for e in list_events(conn)] == ["E1", "E2", "E3", "E4", "E5", "E6"]
    assert [e.id for e in list_events(conn, limit=2)] == ["E5", "E6"]  # latest, oldest first
    assert [e.id for e in list_events(conn, since_id="E4")] == ["E5", "E6"]
    assert [e.id for e in list_events(conn, since_id="E1", limit=2)] == ["E2", "E3"]
    assert [e.id for e in list_events(conn, level=Level.WARN)] == ["E2", "E3", "E5", "E6"]
    assert [e.id for e in list_events(conn, level="high", since_id="E3")] == ["E6"]
    assert list_events(conn, since_id="E6") == []
    with pytest.raises(ValueError):
        list_events(conn, since_id="C00001")


def test_event_joins_the_callers_transaction(conn):
    with pytest.raises(RuntimeError):
        with conn:
            emit(conn, Kind.MERGED, Level.INFO, subject_ids={"merge": "M1", "card": "C00001"})
            raise RuntimeError("state change failed")
    assert list_events(conn) == []
    assert emit(conn, Kind.MERGED, Level.INFO, subject_ids={"merge": "M1"}) == "E1"


def test_all_p1a_kinds_exist():
    expected = (
        "goal_added card_added card_state attempt_started attempt_finished check_failed verdict merged "
        "merge_conflict held unheld paused resumed stopped offering_disabled offering_exhausted "
        "admission_blocked shed policy_applied leak_detected manager_started "
        "goal_state cred_added offering_enabled integrity r2_unavailable r2_cleanup "
        "peer_refused cli_version agy_login "
        "scope_violation uncollected_files recheck_reused baseline r2_preflight r2_place "
        "r2_image_probe source_repo cred_expiring permissions"
    )
    assert {k.value for k in Kind} == set(expected.split())
