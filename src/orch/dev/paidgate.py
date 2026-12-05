"""The paid-test gate (DESIGN §14, §19.4 item 2).

A P0 check that spends a model turn or queries the account runs only when the
user, at a terminal, gave ``--confirm-paid-tests``, saw the expected call count
and routes, and typed ``yes``. Without the flag this prints the plan (a dry run)
and refuses. Without a terminal it refuses. Nothing here reads environment
variables, so no setting can confirm on the user's behalf.

The daily conformance run of §4.7 (P4) is separate and does not use this gate.
"""

from __future__ import annotations

from collections import defaultdict
from collections.abc import Callable, Iterable
from typing import Any, TextIO

CONFIRM_WORD = "yes"
FLAG = "--confirm-paid-tests"


def plan_lines(checks: Iterable[Any]) -> list[str]:
    """Korean plan: one line per check, then totals per route."""
    items = list(checks)
    lines = [f"유료 점검 계획: {len(items)}개 (모델 턴 수는 예상 상한)"]
    per_route: dict[str, list[int]] = defaultdict(lambda: [0, 0])
    for c in items:
        danger = "  [위험: 로그아웃될 수 있음]" if getattr(c, "dangerous", False) else ""
        lines.append(f"  - {c.id}: 경로 {c.route}, 모델 턴 {c.expected_calls}회{danger}")
        per_route[c.route][0] += 1
        per_route[c.route][1] += c.expected_calls
    lines.append("경로별 합계")
    for route in sorted(per_route):
        n, calls = per_route[route]
        lines.append(f"  - {route}: 점검 {n}개, 모델 턴 {calls}회")
    total = sum(c.expected_calls for c in items)
    lines.append(f"전체 모델 턴 {total}회")
    return lines


def confirm_paid(
    checks: Iterable[Any],
    *,
    flag_given: bool,
    isatty: bool,
    input_fn: Callable[[str], str],
    out: TextIO,
) -> bool:
    """True only after the flag, a terminal and the typed word ``yes`` (§19.4 item 2).

    Always prints the plan first. Without ``flag_given`` it stops there (dry run).
    """
    items = list(checks)
    if not items:
        return True
    for line in plan_lines(items):
        out.write(line + "\n")
    if not flag_given:
        out.write(f"실행하지 않았습니다(dry run). 실행하려면 터미널에서 {FLAG}를 붙여 다시 실행하세요.\n")
        return False
    if not isatty:
        out.write(f"{FLAG}는 터미널에서 직접 확인해야 합니다. 터미널이 아니어서 거부합니다.\n")
        return False
    try:
        answer = input_fn(f"위 계획대로 실행하려면 {CONFIRM_WORD}를 입력하세요: ")
    except (EOFError, KeyboardInterrupt):
        out.write("\n입력이 없어 거부합니다.\n")
        return False
    if answer.strip() != CONFIRM_WORD:
        out.write("확인 단어가 달라 거부합니다.\n")
        return False
    return True
