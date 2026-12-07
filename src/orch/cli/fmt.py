"""Plain Korean text for the person (DESIGN §18 cleaning list, §18.1, §19.3).

Every string that came from the manager, the DB or a file goes through
``session.clean_text`` (control, ESC/OSC, bidi, zero-width and tag characters
dropped, secrets masked) before it is shown. Which action runs and on what is
never taken from such text; these helpers only display.
"""

from __future__ import annotations

import time
from collections.abc import Iterable, Mapping
from typing import Any

from orch.human.protocol import Op, describe_ko
from orch.model import CardState, GoalState
from orch.session import clean_text

__all__ = [
    "CARD_STATE_KO",
    "GOAL_STATE_KO",
    "clean_block",
    "clean_line",
    "event_line",
    "goal_line",
    "goal_show_lines",
    "result_ko",
    "when",
]

CARD_STATE_KO = {
    CardState.WAITING.value: "대기",
    CardState.READY.value: "준비",
    CardState.RUNNING.value: "실행 중",
    CardState.CHECKING.value: "검사 중",
    CardState.RED_CHECK.value: "red 확인 중",
    CardState.JUDGING.value: "판정 중",
    CardState.PINNED.value: "고정됨",
    CardState.QUEUED.value: "병합 대기",
    CardState.MERGING.value: "병합 중",
    CardState.MERGED.value: "병합됨",
    CardState.HELD.value: "보류",
    CardState.STOPPED.value: "정지",
    CardState.CANCELLED.value: "취소됨",
}
GOAL_STATE_KO = {
    GoalState.NEEDS_CARDS.value: "카드 필요",
    GoalState.ACTIVE.value: "진행 중",
    GoalState.DONE.value: "끝남",
    GoalState.CANCELLED.value: "취소됨",
}


def clean_line(text: Any, limit: int = 200) -> str:
    """Cleaned, one line, at most ``limit`` characters."""
    flat = " ".join(clean_text(str(text)).split())
    return flat if len(flat) <= limit else flat[: max(1, limit - 1)].rstrip() + "…"


def clean_block(text: Any, *, max_lines: int | None = None, width: int = 300) -> list[str]:
    """Cleaned lines of a multi-line text (diffs, logs). With ``max_lines`` the last line
    says how many were left out."""
    lines = [clean_text(line).rstrip()[:width] for line in str(text).replace("\r\n", "\n").split("\n")]
    while lines and not lines[-1]:
        lines.pop()
    if max_lines is not None and len(lines) > max_lines:
        rest = len(lines) - max_lines + 1
        lines = [*lines[: max_lines - 1], f"… ({rest}줄 더 있음)"]
    return lines


def when(ts: Any) -> str:
    if isinstance(ts, bool) or not isinstance(ts, int | float):
        return "n/a"
    return time.strftime("%m-%d %H:%M:%S", time.localtime(float(ts)))


def _ids_text(subject_ids: Any) -> str:
    if not isinstance(subject_ids, Mapping):
        return ""
    return " ".join(f"{clean_line(k, 20)}={clean_line(v, 80)}" for k, v in sorted(subject_ids.items()))


def _payload_text(payload: Any) -> str:
    if not isinstance(payload, Mapping) or not payload:
        return ""
    parts = [
        f"{clean_line(k, 30)}={clean_line(v, 80)}"
        for k, v in sorted(payload.items(), key=lambda x: str(x[0]))
    ]
    return clean_line(" ".join(parts), 160)


def event_line(ev: Mapping[str, Any]) -> str:
    """``E12 12-05 14:03:01 warn held card=C00001 lineage=L1 reason=...``"""
    parts = [
        clean_line(ev.get("id", "?"), 16),
        when(ev.get("ts")),
        clean_line(ev.get("level", "?"), 8),
        clean_line(ev.get("kind", "?"), 30),
    ]
    subjects = _ids_text(ev.get("subject_ids"))
    if subjects:
        parts.append(subjects)
    payload = _payload_text(ev.get("payload"))
    if payload:
        parts.append(payload)
    return " ".join(parts)


def goal_line(g: Mapping[str, Any]) -> str:
    state = str(g.get("state", ""))
    parts = [clean_line(g.get("id", "?"), 16), GOAL_STATE_KO.get(state, clean_line(state, 20) or "n/a")]
    if g.get("repo_id"):
        parts.append(f"저장소 {clean_line(g['repo_id'], 16)}")
    if g.get("milestone"):
        parts.append(f"마일스톤 {clean_line(g['milestone'], 40)}")
    prompt = g.get("prompt")
    if isinstance(prompt, str) and prompt.strip():
        parts.append("· " + clean_line(prompt.strip().split("\n", 1)[0], 60))
    return " ".join(parts)


def goal_show_lines(result: Mapping[str, Any]) -> list[str]:
    goal = result.get("goal") if isinstance(result.get("goal"), Mapping) else result
    lines = [goal_line(goal)]
    prompt = goal.get("prompt")
    if isinstance(prompt, str) and prompt.strip():
        lines.append("설명:")
        lines += ["  " + line for line in clean_block(prompt, max_lines=12)]
    cards = result.get("cards")
    if isinstance(cards, list):
        lines.append(f"카드 {len(cards)}장")
        for c in cards:
            if not isinstance(c, Mapping):
                continue
            state = str(c.get("state", ""))
            row = f"  {clean_line(c.get('id', '?'), 16)} {CARD_STATE_KO.get(state, clean_line(state, 20))}"
            if c.get("kind"):
                row += f" {clean_line(c['kind'], 12)}"
            if c.get("lineage_id"):
                row += f" {clean_line(c['lineage_id'], 12)}"
            if c.get("title"):
                row += " · " + clean_line(c["title"], 60)
            lines.append(row)
    return lines


def _ids_list(values: Iterable[Any]) -> str:
    vals = [clean_line(v, 16) for v in values]
    if len(vals) > 6:
        return f"{vals[0]}~{vals[-1]}"
    return ", ".join(vals)


def result_ko(op: Op | str, args: Mapping[str, Any], result: Mapping[str, Any] | None) -> str:
    """One plain line for a successful op. Built from the op, its validated args and the
    manager's ids or counts; free text from the result is not echoed."""
    op = Op(op)
    res = dict(result or {})
    if op is Op.STOP:
        n = res.get("attempts")
        tail = f" 멈춘 시도 {n}개." if type(n) is int else ""
        return f"{describe_ko(op, args)}했습니다.{tail}"
    if op is Op.RESUME:
        kept = res.get("kept")
        tail = (
            f" 카드·offering·회사 정지 {kept}개는 그대로 둡니다 (--card/--offering/--vendor로 따로 풉니다)."
            if type(kept) is int and kept > 0
            else ""
        )
        return f"{describe_ko(op, args)}했습니다.{tail}"
    if op is Op.PAUSE:
        return "큐를 일시정지했습니다. 실행 중인 시도는 계속 돕니다."
    if op is Op.UNHOLD:
        return f"{args.get('target', '')}: 보류를 풀었습니다. 실패 횟수를 다시 셉니다."
    if op is Op.GOAL_ADD:
        gid = res.get("goal_id")
        if res.get("pending") is True and gid:
            g = clean_line(gid, 16)
            rid = clean_line(res.get("repo_id") or "", 16)
            return (
                f"새 목표 {g}: 저장소 {rid}를 가져오는 중입니다. 다 가져오면 목표가 생기고 "
                f"카드 파일을 넣을 수 있습니다 (orch goal show {g})."
            )
        head = f"새 목표 {clean_line(gid, 16)}: 넣었습니다." if gid else "새 목표를 넣었습니다."
        return head + " 이제 카드 파일을 넣으면 시작합니다."
    if op is Op.GOAL_CANCEL:
        return f"목표 {args.get('goal_id', '')}: 취소했습니다."
    if op is Op.CARD_ADD:
        cids = res.get("card_ids")
        if isinstance(cids, list) and cids:
            return f"목표 {args.get('goal_id', '')}: 카드 {len(cids)}장을 넣었습니다 ({_ids_list(cids)})."
        return f"목표 {args.get('goal_id', '')}: 카드 파일을 넣었습니다."
    if op is Op.POLICY_APPLY:
        return "제어 파일을 반영했습니다."
    if op is Op.OFFERING_ENABLE:
        return f"offering {args.get('offering_id', '')}: 다시 켰습니다."
    if op is Op.OFFERING_DISABLE:
        return f"offering {args.get('offering_id', '')}: 껐습니다."
    if op is Op.CRED_ADD:
        if args.get("only") == "issued_at":  # DN-11: the date alone
            return "Claude 토큰 발급일을 적었습니다."
        return "관리 프로그램에 자격증명 등록을 알렸습니다."
    return f"{describe_ko(op, args)}: 됐습니다."
