"""Review round 2 (S16): negation, exclusion and unread targets in the word table (§18.1)."""

from __future__ import annotations

import pytest

from orch.human.protocol import Op
from orch.human.wordtable import Action, Ambiguous, NoMatch, interpret

KNOWN = {"G3", "L42", "C00001"}

NEGATED = [
    "G3 취소 안함",
    "G3 취소 안할래",
    "G3 취소 안할게",
    "G3 취소안함",
    "G3 취소 말자",
    "G3 취소 철회",
    "G3 취소 취소",
    "G3 취소 보류",
    "G3 취소는 안할래",
    "G3 안 취소",
    "no, G3 cancel",
    "L42 보류 해제 안함",
    "L42 보류 해제 안할거야",
    "L42 보류 해제는 안할게",
    "C00001 안멈춰",
    "C00001안멈춰",
    "C00001 외 재개",
    "C00001 이외 재개",
    "C00001 이외 다 재개",
    "C00001 외 전부 멈춰",
    "C00001 뺀 나머지 멈춰",
    "C00001 아닌 것 멈춰",
    "other than C00001 resume",
]


@pytest.mark.parametrize("text", NEGATED)
def test_negated_or_excluding_sentence_is_never_the_action(text):
    got = interpret(text, known_ids=KNOWN)
    assert isinstance(got, Ambiguous), got
    assert got.candidates == ()


@pytest.mark.parametrize(
    "text, op",
    [(f"{w} 멈춰", Op.STOP) for w in ("판정자", "검사", "병합", "원격", "맥", "오푸스", "소넷", "작업자")]
    + [("판정자 재개", Op.RESUME), ("작업자 재개", Op.RESUME)],
)
def test_role_host_model_nouns_do_not_widen_to_all(text, op):
    got = interpret(text, known_ids=KNOWN)
    assert isinstance(got, Ambiguous), got
    assert got.candidates == (Action(op, None, "all"),)


@pytest.mark.parametrize(
    "text, want",
    [
        ("L42 보류 해제", Action(Op.UNHOLD, "L42")),
        ("G3 취소", Action(Op.GOAL_CANCEL, "G3")),
        ("C00001 멈춰", Action(Op.STOP, "C00001", "card")),
        ("지금 멈춰", Action(Op.STOP, None, "all")),
        ("멈춰 멈춰", Action(Op.STOP, None, "all")),
    ],
)
def test_plain_orders_still_work(text, want):
    assert interpret(text, known_ids=KNOWN) == want


@pytest.mark.parametrize("text", ["안녕", "안드로이드 앱 만들어", "말씀 좀 물을게"])
def test_words_without_an_action_stay_no_match(text):
    assert interpret(text) == NoMatch()


# --------------------------------------------------------------------------- second check

#: Deferral, keeping and "all but" sentences from the second check (wt.py, wt_neg.py).
NOT_NOW = [
    "L42 보류 해제는 다음에",
    "L42 보류 해제는 좀 있다가",
    "L42 보류 해제 잠깐만",
    "G3 취소는 아직",
    "G3 아직 취소하지",
    "G3 취소는 내일",
    "G3 취소는 나중",
    "G3 취소 미뤄",
    "G3 취소는 다음 기회에",
    "G3 취소 없던 일로",
    "G3 취소할 필요 없어",
    "G3 취소 필요없음",
    "G3 취소 싫어",
    "G3 취소는 무시",
    "G3 취소 그냥 둬",
    "G3 취소해도",
    "forget cancel G3",
    "skip cancel G3",
    "C00001만 남기고 다 멈춰",
    "C00001은 두고 멈춰",
    "C00001만 계속하고 다 멈춰",
    "C00001만 돌리고 멈춰",
    "C00001 재개 잠깐만",
    "C00001 재개는 아직",
    "resume everything but C00001",
    "resume C00001 tomorrow",
    "stop all but C00001",
    "멈춰 그만",
]


@pytest.mark.parametrize("text", NOT_NOW)
def test_not_now_or_all_but_this_is_never_the_action(text):
    got = interpret(text, known_ids=KNOWN)
    assert isinstance(got, Ambiguous), got
    assert got.candidates == ()


@pytest.mark.parametrize("text", ["C 1 멈춰", "C-1 멈춰", "c_1 재개"])
def test_split_id_does_not_widen_to_all(text):
    got = interpret(text, known_ids=KNOWN)
    assert isinstance(got, Ambiguous), got
    assert len(got.candidates) == 1 and got.candidates[0].scope == "all"


@pytest.mark.parametrize(
    "text, want",
    [
        ("잠시 동안 멈춰", Action(Op.STOP, None, "all")),
        ("한동안 멈춰", Action(Op.STOP, None, "all")),
        ("이제 그만 멈춰", Action(Op.STOP, None, "all")),
        ("잠깐 멈춰", Action(Op.STOP, None, "all")),
        ("C00001 안전하게 멈춰", Action(Op.STOP, "C00001", "card")),
        ("C00001 일단 멈춰", Action(Op.STOP, "C00001", "card")),
        ("C00001 멈춰 주세요", Action(Op.STOP, "C00001", "card")),
        ("C00001 중지시켜", Action(Op.STOP, "C00001", "card")),
        ("구글을 멈춰", Action(Op.STOP, "google", "vendor")),
        ("C00001 재개해줘", Action(Op.RESUME, "C00001", "card")),
        ("stop C00001 now", Action(Op.STOP, "C00001", "card")),
        ("G3를 취소해 주세요", Action(Op.GOAL_CANCEL, "G3")),
        ("목표 G3 취소해줘", Action(Op.GOAL_CANCEL, "G3")),
        ("G3 취소 좀 해줘", Action(Op.GOAL_CANCEL, "G3")),
        ("cancel goal G3", Action(Op.GOAL_CANCEL, "G3")),
        ("please cancel G3", Action(Op.GOAL_CANCEL, "G3")),
        ("L42를 보류 해제해 주세요", Action(Op.UNHOLD, "L42")),
        ("L42 카드 보류 해제", Action(Op.UNHOLD, "L42")),
        ("L42 보류 풀어 줘", Action(Op.UNHOLD, "L42")),
        ("unhold L42", Action(Op.UNHOLD, "L42")),
    ],
)
def test_plain_wordings_still_act(text, want):
    assert interpret(text, known_ids=KNOWN) == want
