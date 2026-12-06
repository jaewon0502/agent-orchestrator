"""Review round 2, integration fixer: small unit-level requests (S3 worker rule)."""

from __future__ import annotations

from orch.handoff import render_worker_prompt
from orch.model import CardKind
from test_handoff import GOAL, card

BUILD_RULE = (
    "6. 테스트 파일을 새로 만들거나 고치지 않는다. "
    "수락 테스트는 test 카드가 쓰고, 공통 픽스처는 chore 카드가 넣는다."
)


def test_a_build_worker_is_told_not_to_write_test_files_s3() -> None:
    p = render_worker_prompt(GOAL, card(), marker="m" * 16)
    assert BUILD_RULE in p


def test_other_kinds_may_write_tests_and_get_no_such_rule_s3() -> None:
    for kind in (CardKind.TEST, CardKind.CHORE, CardKind.PLAN):
        p = render_worker_prompt(GOAL, card(kind=kind), marker="m" * 16)
        assert "테스트 파일을 새로 만들거나" not in p
