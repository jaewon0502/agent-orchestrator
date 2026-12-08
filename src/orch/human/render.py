"""Home screen status board, `orch top` and `orch status` (DESIGN §18 P1a 최소판, §18.1).

``load_top_view`` reads the DB through a read-only connection and returns plain
data (:class:`TopView`); values only the manager knows in memory (place
measurements, account limits, whether the control files changed, who waits for
a judge) are passed in, and when they are not they stay unknown. The manager can
send ``TopView.to_dict()`` over the human socket; the CLI turns it back with
``TopView.from_dict`` and renders it.

Rendering rules (§18): unknown values are a gray "n/a" and never green; every
string that came from a worker, a card, a reason or a config name goes through
``session.clean_text`` (control, ESC/OSC, bidi, zero-width and tag characters
dropped, secrets masked), is put on one line and cut to the screen width.
"""

from __future__ import annotations

import unicodedata
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import asdict, dataclass, field
from typing import Any

from orch.control.schema import DOCKER_KINDS
from orch.human.protocol import Op
from orch.model import CardState, GoalState, HoldKind, MergeStatus
from orch.session import clean_text
from orch.store import repo
from orch.store.db import Connection

__all__ = [
    "AGY_LOGIN_KV",
    "CLI_REFUSED_KV",
    "PAUSE_KV_KEY",
    "QUOTA_STALE_S",
    "AttemptView",
    "CliRefusedView",
    "DecisionView",
    "LimitView",
    "NoticeView",
    "OfferingOffView",
    "PlaceView",
    "QuotaView",
    "StopView",
    "TodoItem",
    "TopView",
    "load_top_view",
    "render_status",
    "render_top",
    "todo_items",
]

#: P1a-DEFAULT: the manager keeps the queue pause in kv under this key, as
#: ``true``/``false`` or ``{"since": <epoch s>}``. Missing means not paused.
PAUSE_KV_KEY = "paused"
#: kv key of the shed waste so far (§12 "덜어내기 낭비", §17.5), written by the manager:
#: {"attempts": int, "tokens": int, "usd_est": float}.
SHED_WASTE_KV = "ledger:shed_waste"
#: kv key of the agy login the manager found missing (owner decision 5), written by the
#: manager: {"reason": str, "since": epoch s}; missing or null: not known to be needed.
AGY_LOGIN_KV = "agy:login_needed"
#: kv key of the CLI versions on PATH the manager did not follow (owner decision 3), written
#: by the manager: {harness: {"version": str, "current": str | None, "reason": str,
#: "since": epoch s}}; an entry goes once that harness's CLI is followed again.
CLI_REFUSED_KV = "cli:refused"
#: P1a-DEFAULT: an account limit reading older than this shows '한도 상태 오래됨'.
QUOTA_STALE_S = 15 * 60
#: Disable reasons the token step (op ``cred_add``) fixes, so their '지금 할 일' row opens
#: it (DN-10 c, DN-11): the manager's ``ops.CRED_READ_FAILED``, and the prefix it gives a
#: claude_plan offering an auth_invalid run turned off. ``cred_add`` turns both back on.
CRED_READ_FAILED_KO = "자격증명을 읽지 못했습니다"
TOKEN_REINSERT_KO = "Claude 토큰을 다시 넣어야 함"
#: Cut for one reason string on the board (characters, before width fitting).
REASON_MAX = 80
#: P1a-DEFAULT: cut for a manager notice's text in its '지금 할 일' row (characters). The
#: board fits the row to the screen width; the item's details page shows these 500.
NOTICE_TEXT_MAX = 500

_GRAY, _GREEN, _YELLOW, _RED, _BOLD, _RESET = (
    "\x1b[90m",
    "\x1b[32m",
    "\x1b[33m",
    "\x1b[31m",
    "\x1b[1m",
    "\x1b[0m",
)
_NA = "n/a"


# --------------------------------------------------------------------------- plain data


@dataclass(frozen=True, slots=True)
class QuotaView:
    """Input from the manager: share used of the tightest window of one account."""

    percent: float | None = None  # 0..100, None when unknown
    observed_at: float | None = None


@dataclass(frozen=True, slots=True)
class LimitView:
    limit_owner: str
    percent: float | None = None
    observed_at: float | None = None
    exhausted_until: float | None = None


@dataclass(frozen=True, slots=True)
class PlaceView:
    """One place (§17.1). The manager fills the measured values; None is unknown."""

    host_id: str
    kind: str | None = None
    free_bytes: int | None = None
    pressure: str | None = None  # "normal" | "warn" | "critical" | "unknown"
    blocked_reasons_ko: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class AttemptView:
    attempt_id: str
    card_id: str
    card_state: str
    role: str
    offering_id: str
    host_id: str
    started_at: float


@dataclass(frozen=True, slots=True)
class DecisionView:
    """A '결정 필요' row. kind: lineage_held (3연속), card_held (blocked 등), judge_waiting."""

    kind: str
    target_id: str
    reason: str | None = None
    since: float | None = None
    #: card_held: the HoldKind value (None: held before DB schema 3) and the card's goal,
    #: so a card problem offers goal_cancel next to unhold (DN-02).
    hold_kind: str | None = None
    goal_id: str | None = None


@dataclass(frozen=True, slots=True)
class StopView:
    scope: str  # "all" | "card" | "offering" | "vendor"
    target: str | None
    since: float


@dataclass(frozen=True, slots=True)
class OfferingOffView:
    offering_id: str
    reason: str | None = None


@dataclass(frozen=True, slots=True)
class CliRefusedView:
    """A newer CLI on PATH that orch did not follow; ``current`` stays in use.
    ``version`` None: its version could not be read."""

    harness: str
    version: str | None = None
    current: str | None = None
    reason: str | None = None


@dataclass(frozen=True, slots=True)
class NoticeView:
    """A manager-written '지금 할 일' row (DB schema 3, ``repo.list_notices``)."""

    key: str
    kind: str  # NoticeKind value; it becomes the TodoItem kind
    level: str
    target_id: str | None = None
    text_ko: str = ""
    op: str | None = None
    args: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class TopView:
    now: float
    merged: int
    running: int
    judging: int
    merge_queue: int
    limits: tuple[LimitView, ...] = ()
    places: tuple[PlaceView, ...] = ()
    attempts: tuple[AttemptView, ...] = ()
    decisions: tuple[DecisionView, ...] = ()
    #: False when nobody told us which cards wait for a cross-vendor judge.
    judge_waiting_known: bool = False
    stops: tuple[StopView, ...] = ()
    paused: bool = False
    paused_since: float | None = None
    goals_needing_cards: tuple[str, ...] = ()
    offerings_off: tuple[OfferingOffView, ...] = ()
    unapplied_control: bool | None = None  # None: unknown
    policy_applied: bool = False
    r2_runner_missing: bool | None = None  # None: no applied hosts yet
    agy_model_missing: bool | None = None  # None: unknown
    #: The manager's ``agy usage`` check found agy not logged in (owner decision 5).
    agy_login_needed: bool = False
    agy_login_reason: str | None = None
    #: Newer CLIs on PATH the manager did not follow (owner decision 3).
    cli_refused: tuple[CliRefusedView, ...] = ()
    #: §12 "덜어내기 낭비": attempts shed for memory and the tokens they had spent.
    shed_waste_attempts: int = 0
    shed_waste_tokens: int = 0
    #: Manager notices, highest level first (``repo.list_notices``).
    notices: tuple[NoticeView, ...] = ()
    #: DN-28: the launchd agents are not loaded and the person did not say "하지 않음".
    #: Set by the CLI (``HomeScreen``), never by the manager.
    launchd_missing: bool = False

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: Mapping[str, Any]) -> TopView:
        def many(key: str, typ: type) -> tuple[Any, ...]:
            return tuple(typ(**_known(typ, item)) for item in d.get(key) or ())

        base = _known(cls, d)
        base.update(
            limits=many("limits", LimitView),
            places=tuple(
                PlaceView(
                    **{**_known(PlaceView, p), "blocked_reasons_ko": tuple(p.get("blocked_reasons_ko") or ())}
                )
                for p in d.get("places") or ()
            ),
            attempts=many("attempts", AttemptView),
            decisions=many("decisions", DecisionView),
            stops=many("stops", StopView),
            goals_needing_cards=tuple(d.get("goals_needing_cards") or ()),
            offerings_off=many("offerings_off", OfferingOffView),
            cli_refused=many("cli_refused", CliRefusedView),
            notices=many("notices", NoticeView),
        )
        return cls(**base)


def _known(cls: type, d: Mapping[str, Any]) -> dict[str, Any]:
    names = cls.__dataclass_fields__  # type: ignore[attr-defined]
    return {k: v for k, v in d.items() if k in names}


@dataclass(frozen=True, slots=True)
class TodoItem:
    """One numbered '지금 할 일' row (§18.1). ``op`` None: a setup step to do by hand."""

    number: int
    kind: str
    target_id: str | None
    label_ko: str
    op: str | None
    args: dict[str, Any] = field(default_factory=dict)


# --------------------------------------------------------------------------- loading


def _count(conn: Connection, sql: str, args: Sequence[Any] = ()) -> int:
    return int(conn.execute(sql, list(args)).fetchone()[0])


def _paused(conn: Connection) -> tuple[bool, float | None]:
    value = repo.kv_get(conn, PAUSE_KV_KEY)
    if isinstance(value, Mapping):
        since = value.get("since")
        return True, float(since) if isinstance(since, int | float) and not isinstance(since, bool) else None
    return value is True, None


def load_top_view(
    conn_ro: Connection,
    *,
    now: float,
    places: Iterable[PlaceView] | None = None,
    quota: Mapping[str, QuotaView] | None = None,
    unapplied_control: bool | None = False,
    judge_waiting: Mapping[str, str] | None = None,
    agy_model_missing: bool | None = None,
) -> TopView:
    """Read the board from the DB (read-only queries only).

    ``places``: measured places from the manager; enabled hosts it does not cover
    are listed with unknown values. ``quota``: limit_owner -> reading.
    ``judge_waiting``: card id -> reason for cards waiting for a cross-vendor
    judge (None: unknown). ``agy_model_missing``: aliases.toml on disk has an
    empty agy model (the manager or CLI learns this from load_control errors).
    """
    # P1a-DEFAULT: merged counts every merge so far, not a time window.
    merged = _count(conn_ro, "SELECT COUNT(*) FROM merges WHERE status = ?", [MergeStatus.MERGED.value])
    queue = _count(
        conn_ro,
        "SELECT COUNT(*) FROM merges WHERE status IN (?, ?)",
        [MergeStatus.QUEUED.value, MergeStatus.COMMITTING.value],
    )
    running = _count(conn_ro, "SELECT COUNT(*) FROM attempts WHERE ended_at IS NULL")
    judging = _count(conn_ro, "SELECT COUNT(*) FROM cards WHERE state = ?", [CardState.JUDGING.value])

    quota = dict(quota or {})
    owners = [
        r[0]
        for r in conn_ro.execute(
            "SELECT DISTINCT limit_owner FROM offerings WHERE in_config = 1 ORDER BY limit_owner"
        )
    ]
    owners += sorted(o for o in quota if o not in owners)
    limits = tuple(
        LimitView(
            limit_owner=o,
            percent=quota[o].percent if o in quota else None,
            observed_at=quota[o].observed_at if o in quota else None,
            exhausted_until=repo.exhausted_until(conn_ro, o, now=now),
        )
        for o in owners
    )

    given = {p.host_id: p for p in (places or ())}
    place_rows: list[PlaceView] = []
    hosts = repo.list_hosts(conn_ro)
    for h in hosts:
        if not h.enabled:
            continue
        place_rows.append(given.pop(h.id, None) or PlaceView(host_id=h.id, kind=h.kind))
    place_rows += list(given.values())

    attempts = tuple(
        AttemptView(
            attempt_id=r["id"],
            card_id=r["card_id"],
            card_state=r["state"],
            role=r["role"],
            offering_id=r["offering_id"],
            host_id=r["host_id"],
            started_at=r["started_at"],
        )
        for r in conn_ro.execute(
            "SELECT a.id, a.card_id, a.role, a.offering_id, a.host_id, a.started_at, c.state "
            "FROM attempts a JOIN cards c ON c.id = a.card_id "
            "WHERE a.ended_at IS NULL ORDER BY a.started_at, a.rowid"
        )
    )

    decisions: list[DecisionView] = []
    held_lineages = set()
    for r in conn_ro.execute(
        "SELECT id, hold_reason, updated_at FROM lineages WHERE held = 1 ORDER BY rowid"
    ):
        held_lineages.add(r["id"])
        decisions.append(DecisionView("lineage_held", r["id"], r["hold_reason"], r["updated_at"]))
    # SELECT *: a schema-2 DB (the CLI may read it before the manager migrated) has no
    # hold_kind column.
    for r in conn_ro.execute("SELECT * FROM cards WHERE state = ? ORDER BY rowid", [CardState.HELD.value]):
        if r["lineage_id"] not in held_lineages:
            hk = r["hold_kind"] if "hold_kind" in r.keys() else None
            decisions.append(
                DecisionView("card_held", r["id"], r["hold_reason"], r["updated_at"], hk, r["goal_id"])
            )
    for card_id, reason in (judge_waiting or {}).items():
        decisions.append(DecisionView("judge_waiting", card_id, reason, None))

    stops = tuple(
        StopView(scope=s.scope.value, target=s.target, since=s.created_at) for s in repo.active_stops(conn_ro)
    )
    paused, paused_since = _paused(conn_ro)
    goals = tuple(g.id for g in repo.list_goals(conn_ro, states=[GoalState.NEEDS_CARDS]))
    off = tuple(
        OfferingOffView(o.offering.id, o.disabled_reason) for o in repo.list_offerings(conn_ro) if o.disabled
    )
    applied = repo.latest_policy_snapshot(conn_ro) is not None
    r2_missing = None if not applied else not any(h.enabled and h.kind in DOCKER_KINDS for h in hosts)
    waste = repo.kv_get(conn_ro, SHED_WASTE_KV)
    waste = waste if isinstance(waste, Mapping) else {}
    login = repo.kv_get(conn_ro, AGY_LOGIN_KV)
    login_reason = login.get("reason") if isinstance(login, Mapping) else None
    return TopView(
        now=now,
        merged=merged,
        running=running,
        judging=judging,
        merge_queue=queue,
        limits=limits,
        places=tuple(place_rows),
        attempts=attempts,
        decisions=tuple(decisions),
        judge_waiting_known=judge_waiting is not None,
        stops=stops,
        paused=paused,
        paused_since=paused_since,
        goals_needing_cards=goals,
        offerings_off=off,
        unapplied_control=unapplied_control,
        policy_applied=applied,
        r2_runner_missing=r2_missing,
        agy_model_missing=agy_model_missing,
        shed_waste_attempts=_int(waste.get("attempts")),
        shed_waste_tokens=_int(waste.get("tokens")),
        agy_login_needed=isinstance(login, Mapping),
        agy_login_reason=login_reason if isinstance(login_reason, str) and login_reason else None,
        cli_refused=_cli_refused(repo.kv_get(conn_ro, CLI_REFUSED_KV)),
        notices=tuple(
            NoticeView(
                key=n.key,
                kind=n.kind.value,
                level=n.level,
                target_id=n.target_id,
                text_ko=n.text_ko,
                op=n.op,
                args=dict(n.args),
            )
            for n in repo.list_notices(conn_ro)
        ),
    )


def _int(value: Any) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) and value > 0 else 0


def _cli_refused(value: Any) -> tuple[CliRefusedView, ...]:
    """The manager's CLI_REFUSED_KV record; malformed entries are skipped."""
    if not isinstance(value, Mapping):
        return ()
    out: list[CliRefusedView] = []
    for harness, rec in sorted(value.items()):
        if not isinstance(harness, str) or not isinstance(rec, Mapping):
            continue
        version, current, reason = rec.get("version"), rec.get("current"), rec.get("reason")
        out.append(
            CliRefusedView(
                harness=harness,
                version=version if isinstance(version, str) and version else None,
                current=current if isinstance(current, str) and current else None,
                reason=reason if isinstance(reason, str) and reason else None,
            )
        )
    return tuple(out)


# --------------------------------------------------------------------------- text helpers


def _c(text: Any, limit: int = REASON_MAX) -> str:
    """Clean (§18 list), one line, at most ``limit`` characters."""
    flat = " ".join(clean_text(str(text)).split())
    return flat if len(flat) <= limit else flat[: limit - 1].rstrip() + "…"


def _cw(ch: str) -> int:
    if unicodedata.combining(ch):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


def _width(text: str) -> int:
    return sum(_cw(ch) for ch in text)


def _dur(seconds: float) -> str:
    s = max(0, int(seconds))
    if s < 60:
        return f"{s}초"
    if s < 3600:
        return f"{s // 60}분 {s % 60}초"
    return f"{s // 3600}시간 {s % 3600 // 60}분"


def _gib(n: int) -> str:
    return f"{n / 1024**3:.1f}GiB"


Span = tuple[str, str | None]


def _line(spans: Sequence[Span], width: int, color: bool) -> str:
    """Join styled spans, cut to ``width`` display columns (ANSI codes not counted).

    A cut line ends in "…" and stays within ``width`` columns.
    """
    if sum(_width(t) for t, _ in spans) > width:
        kept: list[Span] = []
        used = 0
        for text, style in spans:
            part = ""
            for ch in text:
                if used + _cw(ch) > width - 1:
                    break
                part += ch
                used += _cw(ch)
            if part:
                kept.append((part, style))
            if len(part) < len(text):
                break
        kept.append(("…", None))
        spans = kept
    return "".join(f"{style}{text}{_RESET}" if color and style else text for text, style in spans)


def _na() -> Span:
    return (_NA, _GRAY)


def _pressure(p: str | None) -> Span:
    if p == "normal":
        return ("normal", _GREEN)
    if p == "warn":
        return ("warn", _YELLOW)
    if p == "critical":
        return ("critical", _RED)
    return _na()


def _limit_spans(lim: LimitView, now: float) -> list[Span]:
    spans: list[Span] = [(_c(lim.limit_owner, 40) + " ", None)]
    if lim.exhausted_until is not None and lim.exhausted_until > now:
        return [*spans, (f"소진 ({_dur(lim.exhausted_until - now)} 뒤 풀림)", _RED)]
    if lim.percent is None or lim.observed_at is None:
        return [*spans, ("한도 상태 모름", _GRAY)]
    if now - lim.observed_at > QUOTA_STALE_S:
        return [*spans, ("한도 상태 오래됨", _GRAY)]
    pct = float(lim.percent)
    style = _GREEN if pct < 80 else _YELLOW if pct < 95 else _RED
    return [*spans, (f"{pct:.0f}%", style)]


_DECISION_KO = {"lineage_held": "3연속 보류", "card_held": "보류", "judge_waiting": "교차 판정자 대기"}
_SCOPE_KO = {"card": "카드", "offering": "offering", "vendor": "회사"}


def _stop_text(s: StopView, now: float) -> str:
    if s.scope == "all":
        return f"전체 정지 중 ({_dur(now - s.since)}째)"
    return f"{_SCOPE_KO.get(s.scope, _c(s.scope, 20))} {_c(s.target or '', 60)} 정지 중"


def _pause_text(view: TopView) -> str:
    if view.paused_since is None:
        return "큐 일시정지 중"
    return f"큐 일시정지 중 ({_dur(view.now - view.paused_since)}째)"


# --------------------------------------------------------------------------- 지금 할 일

_OP_VALUES = frozenset(o.value for o in Op)


def todo_items(view: TopView) -> list[TodoItem]:
    """The numbered '지금 할 일' list for P1a (§18.1 table, P1a rows), in that order:
    stops and pause, holds, goals needing a card file, control files to apply, the agy
    login, offerings to turn back on, CLI versions not followed, manager notices (highest
    level first), then setup steps
    (P1a-DEFAULT order: the login comes before the offerings it turned off). A full stop
    and a pause are one item, since `resume` with scope all lifts both."""
    rows: list[tuple[str, str | None, str, str | None, dict[str, Any]]] = []
    full = any(s.scope == "all" for s in view.stops)
    if full:
        label = "전체 정지 중입니다. 재개 (본인 확인)"
        if view.paused:
            label = "전체 정지와 큐 일시정지 중입니다. 재개 (본인 확인)"
        rows.append(("resume_all", None, label, Op.RESUME.value, {"scope": "all"}))
    elif view.paused:
        rows.append(
            ("resume_pause", None, f"{_pause_text(view)}입니다. 재개", Op.RESUME.value, {"scope": "all"})
        )
    for s in view.stops:
        if s.scope == "all" or s.target is None:
            continue
        rows.append(
            (
                f"resume_{s.scope}",
                s.target,
                f"{_stop_text(s, view.now)}. 재개 (본인 확인)",
                Op.RESUME.value,
                {"scope": s.scope, "target": s.target},
            )
        )
    for d in view.decisions:
        if d.kind not in ("lineage_held", "card_held"):
            continue
        what = "3연속 실패로 보류" if d.kind == "lineage_held" else "보류"
        reason = f": {_c(d.reason, 60)}" if d.reason else ""
        rows.append(
            (
                "unhold",
                d.target_id,
                f"{d.target_id} {what}{reason}. 요약 보고 보류 해제 (본인 확인)",
                Op.UNHOLD.value,
                {"target": d.target_id},
            )
        )
        if d.hold_kind == HoldKind.CARD_PROBLEM.value and d.goal_id:
            # DN-02: with nothing changed the unhold is refused; the card is fixed by
            # cancelling the goal and adding the fixed card (P1a has no card edit).
            rows.append(
                (
                    "goal_cancel",
                    d.goal_id,
                    f"{d.target_id} 카드 문제: 카드를 고쳐야 하면 목표 {d.goal_id} 취소",
                    Op.GOAL_CANCEL.value,
                    {"goal_id": d.goal_id},
                )
            )
    for g in view.goals_needing_cards:
        rows.append(
            (
                "card_file",
                g,
                f"목표 {g}에 계획 카드가 필요합니다. 카드 파일(JSON) 경로를 넣으세요",
                Op.CARD_ADD.value,
                {"goal_id": g},
            )
        )
    if view.unapplied_control:
        rows.append(
            (
                "policy_apply",
                None,
                "제어 파일이 바뀌었습니다. 바뀐 내용을 보고 반영 (본인 확인)",
                Op.POLICY_APPLY.value,
                {},
            )
        )
    if view.agy_login_needed:
        why = f": {_c(view.agy_login_reason, 60)}" if view.agy_login_reason else ""
        rows.append(
            (
                "agy_login",
                None,
                f"agy 로그인 필요{why}. 터미널에서 orch-p0 agy-login을 실행해 orch 전용 agy 로그인 홈에서 "
                "Google 계정으로 로그인하세요(orch-p0 agy-status로 확인). 관리 프로그램이 다시 확인한 뒤 "
                "꺼 둔 agy offering을 켭니다",
                None,
                {},
            )
        )
    for o in view.offerings_off:
        reason = f": {_c(o.reason, 60)}" if o.reason else ""
        if o.reason == CRED_READ_FAILED_KO or (o.reason or "").startswith(TOKEN_REINSERT_KO):
            # The token step turns it back on (cred_add); turning it on alone would fail again.
            label = f"offering {_c(o.offering_id, 80)} 꺼짐{reason}. Claude 토큰 넣기"
            rows.append(("offering_token", o.offering_id, label, Op.CRED_ADD.value, {}))
            continue
        rows.append(
            (
                "offering_enable",
                o.offering_id,
                f"offering {_c(o.offering_id, 80)} 꺼짐{reason}. 다시 켜기",
                Op.OFFERING_ENABLE.value,
                {"offering_id": o.offering_id},
            )
        )
    for r in view.cli_refused:
        # Worded so no particle follows a version number (은/는 would depend on how it reads).
        what = f"새 {_c(r.version, 20)} 버전은" if r.version else "버전을 읽지 못한 새 실행 파일은"
        why = f": {_c(r.reason, 60)}" if r.reason else ""
        keep = f". 지금 {_c(r.current, 20)} 버전을 계속 씁니다" if r.current else ""
        rows.append(
            (
                "cli_refused",
                r.harness,
                f"{_c(r.harness, 20)} {what} 쓰지 않습니다{why}{keep}",
                None,
                {},
            )
        )
    for n in view.notices:
        # Manager notices (DB schema 3): the manager clears a row once it no longer holds.
        op = n.op if n.op in _OP_VALUES else None
        rows.append((n.kind, n.target_id, _c(n.text_ko, NOTICE_TEXT_MAX), op, dict(n.args) if op else {}))
    if view.launchd_missing:
        label = "관리 프로그램 상주·감시 작업(launchd)이 등록되어 있지 않습니다. "
        rows.append(("launchd", None, label + "등록하거나 '하지 않음'을 고르세요", None, {}))
    if view.r2_runner_missing:
        rows.append(
            (
                "setup_r2",
                None,
                "R2 실행 장소가 없습니다. hosts.toml에서 docker_local이나 원격 VM을 켜고 반영하세요",
                None,
                {},
            )
        )
    if view.agy_model_missing:
        rows.append(
            (
                "setup_agy_model",
                None,
                "agy 모델 이름이 비어 있습니다. aliases.toml의 harness.agy 칸을 채우고 반영하세요",
                None,
                {},
            )
        )
    return [
        TodoItem(number=i, kind=k, target_id=t, label_ko=label, op=op, args=args)
        for i, (k, t, label, op, args) in enumerate(rows, start=1)
    ]


# --------------------------------------------------------------------------- rendering


def render_top(view: TopView, *, width: int = 100, color: bool = True) -> str:
    """The status board on top of the home screen and `orch top` (§18 P1a 최소판)."""
    width = max(20, int(width))
    now = view.now
    lines: list[list[Span]] = []
    b = _BOLD
    lines.append(
        [
            ("병합 ", b),
            (str(view.merged), None),
            (" · 진행 ", b),
            (str(view.running), None),
            (" · 판정 대기 ", b),
            (str(view.judging), None),
            (" · 병합 대기열 ", b),
            (str(view.merge_queue), None),
        ]
    )
    lim: list[Span] = [("한도 ", b)]
    if not view.limits:
        lim.append(_na())
    for i, x in enumerate(view.limits):
        if i:
            lim.append((" · ", None))
        lim += _limit_spans(x, now)
    lines.append(lim)

    if not view.places:
        lines.append([("장소 ", b), _na()])
    for p in view.places:
        row: list[Span] = [("장소 ", b), (_c(p.host_id, 40), None), (" 여유 ", None)]
        row.append((_gib(p.free_bytes), None) if p.free_bytes is not None else _na())
        row += [(" 압박 ", None), _pressure(p.pressure)]
        lines.append(row)
        for r in p.blocked_reasons_ko:
            lines.append([("     입장 막힘: ", _YELLOW), (_c(r), None)])
    if view.shed_waste_attempts:
        lines.append(
            [
                ("덜어내기 낭비 ", b),
                (f"시도 {view.shed_waste_attempts}개 · 토큰 {view.shed_waste_tokens:,}", None),
            ]
        )

    stop_parts = [_stop_text(s, now) for s in view.stops]
    if view.paused:
        stop_parts.append(_pause_text(view))
    if stop_parts:
        lines.append([("정지 ", b), (" · ".join(stop_parts), _RED)])
    else:
        lines.append([("정지 ", b), ("없음", None)])

    lines.append([(f"실행 중 ({len(view.attempts)})", b)])
    for a in view.attempts:
        lines.append(
            [
                ("  ", None),
                (f"{a.attempt_id} {a.card_id} ", None),
                (_c(a.card_state, 20) + " ", None),
                (_c(a.role, 12) + " ", None),
                (_c(a.offering_id, 60) + " ", None),
                (_c(a.host_id, 30) + " ", None),
                (_dur(now - a.started_at), None),
            ]
        )

    lines.append([(f"결정 필요 ({len(view.decisions)})", b)])
    for d in view.decisions:
        row = [("  ", None), (f"{d.target_id} ", None), (_DECISION_KO.get(d.kind, _c(d.kind, 20)), _YELLOW)]
        if d.reason:
            row.append((": " + _c(d.reason), None))
        lines.append(row)
    if not view.judge_waiting_known:
        lines.append([("  교차 판정자 대기 ", None), _na()])

    todos = todo_items(view)
    lines.append([(f"지금 할 일 ({len(todos)})", b)])
    for t in todos:
        lines.append([(f"  {t.number}. ", None), (t.label_ko, None)])
    if view.unapplied_control is None:
        lines.append([("  제어 파일 반영 여부 ", None), _na()])
    return "\n".join(_line(spans, width, color) for spans in lines) + "\n"


def render_status(view: TopView) -> str:
    """One-shot summary without ANSI codes, for pipes and `orch status` (§18.1, §19.3).

    Lists the held and stopped ids so a script can see what waits for the person.
    """
    now = view.now
    out = [
        f"병합 {view.merged}, 진행 {view.running}, 판정 대기 {view.judging}, 병합 대기열 {view.merge_queue}",
    ]
    lims = []
    for x in view.limits:
        text = "".join(t for t, _ in _limit_spans(x, now))
        lims.append(text)
    out.append("한도: " + (", ".join(lims) if lims else _NA))
    places = []
    for p in view.places:
        free = _gib(p.free_bytes) if p.free_bytes is not None else _NA
        pressure = p.pressure if p.pressure in ("normal", "warn", "critical") else _NA
        text = f"{_c(p.host_id, 40)} 여유 {free} 압박 {pressure}"
        if p.blocked_reasons_ko:
            text += " (입장 막힘: " + "; ".join(_c(r) for r in p.blocked_reasons_ko) + ")"
        places.append(text)
    out.append("장소: " + (", ".join(places) if places else _NA))
    stops = [_stop_text(s, now) for s in view.stops] + ([_pause_text(view)] if view.paused else [])
    out.append("정지: " + (", ".join(stops) if stops else "없음"))
    out.append(f"실행 중: {len(view.attempts)}")
    for a in view.attempts:
        out.append(
            f"  {a.attempt_id} {a.card_id} {_c(a.card_state, 20)} {_c(a.offering_id, 60)} "
            f"{_c(a.host_id, 30)} {_dur(now - a.started_at)}"
        )
    decisions = [f"{d.target_id}({_DECISION_KO.get(d.kind, _c(d.kind, 20))})" for d in view.decisions]
    if not view.judge_waiting_known:
        decisions.append(f"교차 판정자 대기 {_NA}")
    out.append("결정 필요: " + (", ".join(decisions) if decisions else "없음"))
    todos = todo_items(view)
    out.append(f"지금 할 일: {len(todos)}")
    for t in todos:
        out.append(f"  {t.number}. {t.label_ko}")
    if view.unapplied_control is None:
        out.append(f"제어 파일 반영 여부: {_NA}")
    # Every piece above that came from the DB or the manager went through _c already.
    return "\n".join(out) + "\n"
