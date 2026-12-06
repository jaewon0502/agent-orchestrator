"""orch.human.wordtable: the P1a input-box word table (§18.1). Table-driven."""

from __future__ import annotations

import pytest

from orch import redact
from orch.human.protocol import Op, validate_args
from orch.human.wordtable import (
    Action,
    Ambiguous,
    NewGoal,
    NoMatch,
    SecretDetected,
    interpret,
)

FAKE_OAUTH = "sk-ant-oat01-" + "Zq9x" * 10  # token-shaped, not a real token
OFFERING = "claude.claude_plan.default.high"

ACTIONS = [
    # (text, op, target, scope)
    ("L42 보류 풀어 줘", Op.UNHOLD, "L42", None),
    ("L42 보류 해제", Op.UNHOLD, "L42", None),
    ("L42를 보류 해제해 주세요", Op.UNHOLD, "L42", None),
    ("C00007 보류를 풀어", Op.UNHOLD, "C00007", None),
    ("unhold L42", Op.UNHOLD, "L42", None),
    ("멈춰", Op.STOP, None, "all"),
    ("전체 정지", Op.STOP, None, "all"),
    ("다 멈춰!", Op.STOP, None, "all"),
    ("stop", Op.STOP, None, "all"),
    ("ＳＴＯＰ", Op.STOP, None, "all"),  # full width
    ("멈​춰", Op.STOP, None, "all"),  # zero-width inside the word
    ("C00001 멈춰", Op.STOP, "C00001", "card"),
    ("C00001은 중지해", Op.STOP, "C00001", "card"),
    ("google 멈춰", Op.STOP, "google", "vendor"),
    ("구글 정지", Op.STOP, "google", "vendor"),
    ("앤트로픽 중지", Op.STOP, "anthropic", "vendor"),
    (f"{OFFERING} 멈춰", Op.STOP, OFFERING, "offering"),
    ("일시정지", Op.PAUSE, None, None),
    ("잠깐 일시 중지", Op.PAUSE, None, None),
    ("pause", Op.PAUSE, None, None),
    ("재개", Op.RESUME, None, "all"),
    ("다시 시작해", Op.RESUME, None, "all"),
    ("전체 정지 풀어 줘", Op.RESUME, None, "all"),
    ("일시정지 해제", Op.RESUME, None, "all"),
    ("resume", Op.RESUME, None, "all"),
    ("C00003 재개", Op.RESUME, "C00003", "card"),
    (f"{OFFERING} 다시 시작", Op.RESUME, OFFERING, "offering"),
    ("반영해 줘", Op.POLICY_APPLY, None, None),
    ("제어 파일 적용", Op.POLICY_APPLY, None, None),
    ("policy apply", Op.POLICY_APPLY, None, None),
    ("G3 취소", Op.GOAL_CANCEL, "G3", None),
    ("cancel G12", Op.GOAL_CANCEL, "G12", None),
]


@pytest.mark.parametrize("text, op, target, scope", ACTIONS)
def test_actions(text, op, target, scope):
    got = interpret(text)
    assert got == Action(op, target, scope), got
    # The action's args always pass the protocol check (policy_apply gets plan_hash later).
    if op is not Op.POLICY_APPLY:
        validate_args(op, got.args())


NOT_ACTIONS = [
    # Negation must never become the negated action (§18.1).
    "L42 보류 해제하지 마",
    "L42 보류 풀지 마",
    "L42 보류 해제하지마",
    "A221 승인하지 마",
    "멈추지 마",
    "정지하지 말고 계속",
    "재개 안 해",
    "C00001 말고 C00002 멈춰",
    "don't stop",
    "do not resume",
    "not now, stop later",
    "반영 금지",
    "취소 안해",
    "G3 취소하지 않아도 돼",
    # Two actions or two targets.
    "멈춰 그리고 재개",
    "일시정지하고 반영",
    "L42 L43 보류 풀어",
    "C00001 C00002 멈춰",
    "C00001 google 멈춰",
    "전체 C00001 멈춰",
    # Wrong kind of target, or a target where none fits.
    "L42 멈춰",
    "A221 보류 풀어",
    "C00001 일시정지",
    "G3 반영",
    "C00001 취소",
    "보류 풀어",
    "취소",
]


@pytest.mark.parametrize("text", NOT_ACTIONS)
def test_ambiguous(text):
    got = interpret(text)
    assert isinstance(got, Ambiguous), got
    assert got.reason_ko


def test_negation_offers_no_candidates():
    for text in ("L42 보류 해제하지 마", "A221 승인하지 마"):
        got = interpret(text)
        assert isinstance(got, Ambiguous) and got.candidates == ()


def test_two_actions_list_candidates():
    got = interpret("멈춰 그리고 재개")
    assert isinstance(got, Ambiguous)
    assert set(got.candidates) == {Action(Op.STOP, None, "all"), Action(Op.RESUME, None, "all")}
    got = interpret("L42 L43 보류 풀어")
    assert got.candidates == (Action(Op.UNHOLD, "L42"), Action(Op.UNHOLD, "L43"))


@pytest.mark.parametrize(
    "text, has_reason",
    [
        ("A221 승인해", True),
        ("approve A221", True),
        ("A221 거절", True),
        ("로그인 버그를 고쳐 줘", False),
        ("안녕", False),
        ("", False),
        ("   ", False),
        ("L42", False),
    ],
)
def test_no_match(text, has_reason):
    got = interpret(text)
    assert isinstance(got, NoMatch), got
    assert (got.reason_ko is not None) is has_reason
    if has_reason:
        assert "P1b" in got.reason_ko


def test_known_ids():
    assert interpret("L42 보류 풀어", known_ids={"L42"}) == Action(Op.UNHOLD, "L42")
    got = interpret("L42 보류 풀어", known_ids={"L41", "C00001"})
    assert isinstance(got, Ambiguous) and "L42" in got.reason_ko
    got = interpret("C00009 멈춰", known_ids=set())
    assert isinstance(got, Ambiguous)
    got = interpret(f"{OFFERING} 멈춰", known_ids={"L1"})
    assert isinstance(got, Ambiguous)
    # A vendor name is not a manager id; known_ids does not apply.
    assert interpret("google 멈춰", known_ids=set()) == Action(Op.STOP, "google", "vendor")


@pytest.mark.parametrize(
    "text, goal",
    [
        ("목표: 로그인 버그 고치기", "로그인 버그 고치기"),
        ("새 목표: API는 바꾸지 말고 캐시 추가", "API는 바꾸지 말고 캐시 추가"),
        ("goal: stop button on the form", "stop button on the form"),
        ("목표： 전각 콜론", "전각 콜론"),
    ],
)
def test_new_goal_marker_keeps_text(text, goal):
    assert interpret(text) == NewGoal(goal)


def test_empty_goal_marker():
    assert interpret("목표:   ") == NoMatch()


@pytest.mark.parametrize(
    "text",
    [
        FAKE_OAUTH,
        f"이거 넣어 줘 {FAKE_OAUTH}",
        f"목표: {FAKE_OAUTH} 로 로그인",
        f"L42 보류 풀어 {FAKE_OAUTH}",
        f"{FAKE_OAUTH} 하지 마",
        "hf_" + "a1B2" * 9,
    ],
)
def test_secret_first_nothing_kept(text):
    got = interpret(text)
    assert isinstance(got, SecretDetected), got
    assert got.kinds
    dump = repr(got) + "".join(str(getattr(got, f)) for f in got.__slots__)
    assert FAKE_OAUTH[:16] not in dump and "a1B2a1B2" not in dump
    assert "자격증명" in got.hint_ko


def test_registered_fingerprint():
    secret = "opaque-value-91827364"
    fps = {redact.fingerprint(secret)}
    got = interpret(f"이 값 '{secret}' 넣어", fingerprints=fps)
    assert got == SecretDetected(("registered",))
    assert interpret(f"이 값 {secret}. 멈춰", fingerprints=fps) == SecretDetected(("registered",))
    assert interpret("멈춰", fingerprints=fps) == Action(Op.STOP, None, "all")


def test_oauth_kind_named():
    assert interpret(FAKE_OAUTH) == SecretDetected(("anthropic_oauth_token",))


def test_offering_alias_is_not_an_id():
    off = "agy.google_plan.A1.high"
    assert interpret(f"{off} 멈춰") == Action(Op.STOP, off, "offering")


def test_lower_case_ids_are_not_ids():
    # P1a-DEFAULT: ids are upper-case only, as the screen shows them.
    got = interpret("l42 보류 풀어")
    assert isinstance(got, Ambiguous)


def test_non_string_input():
    assert interpret(None) == NoMatch()  # type: ignore[arg-type]
