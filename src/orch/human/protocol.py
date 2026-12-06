"""Messages on the human socket (DESIGN §2.1, §18.1, §19.3).

One JSON object per line, UTF-8, at most :data:`MAX_MESSAGE_BYTES` including the
newline. Duplicate keys, NaN and Infinity are refused.

Request::

    {"v": 1, "id": "<client id>", "op": "<op>", "args": {...}, "confirm": {...}?}

Response::

    {"v": 1, "id": "<same id>", "ok": true, "result": {...}}
    {"v": 1, "id": "<same id>", "ok": false, "error": {"code": "...", "message_ko": "..."}}
    {"v": 1, "id": "<same id>", "ok": false,
     "challenge": {"challenge_id": "...", "expires_at": <epoch s>, "hint_ko": "..."}}

``args`` are checked strictly per op: unknown keys, wrong types and ids of the
wrong kind are refused here, before the manager sees them. Free text (goal
prompt, card file, notes) is checked for secrets (§6.4, §18.1): a request that
carries one is refused and the text is never echoed back.

``confirm`` answers an identity challenge (interpretation H, §0 H). The code is
never sent by the manager over the socket; it is written to the peer's
controlling terminal (see orch.human.identity).

The peer check (orch.peercheck) can refuse or limit a connection; the error
codes in :data:`PEER_REFUSAL_CODES` then carry a short Korean reason. A terminal
limited to :data:`STOP_ONLY_OPS` also gets that reason in its ``status``/``top``
result under :data:`LIMIT_NOTE_KEY`, so the board can show it.
"""

from __future__ import annotations

import hashlib
import json
import re
import secrets
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from enum import StrEnum
from typing import Any

from orch import ids, redact
from orch.control.schema import VENDORS
from orch.model import GoalState

__all__ = [
    "ALWAYS_IDENTITY_OPS",
    "CONDITIONAL_IDENTITY_OPS",
    "CRED_KINDS",
    "IDENTITY_OPS",
    "LIMIT_NOTE_KEY",
    "MAX_MESSAGE_BYTES",
    "PEER_REFUSAL_CODES",
    "PROTOCOL_VERSION",
    "READONLY_OPS",
    "STOP_ONLY_OPS",
    "STOP_SCOPES",
    "Challenge",
    "Confirm",
    "Error",
    "ErrorCode",
    "Op",
    "ProtocolError",
    "Request",
    "Response",
    "challenge_response",
    "decode_request",
    "decode_response",
    "describe_ko",
    "encode_request",
    "encode_response",
    "fail",
    "make_request",
    "new_request_id",
    "ok",
    "request_hash",
    "validate_args",
]

PROTOCOL_VERSION = 1
#: P1a-DEFAULT: 256 KiB per line. A card file of a few dozen cards fits; anything
#: larger is refused before it is parsed.
MAX_MESSAGE_BYTES = 256 * 1024


class Op(StrEnum):
    """P1a ops (§14 P1a "자립 CLI", §19.3). The CLI subcommand is in the comment."""

    STATUS = "status"  # orch status
    TOP = "top"  # orch top
    EVENTS = "events"  # orch events [--level]
    LOG_ATTEMPT = "log_attempt"  # orch log attempt <id>
    GOAL_ADD = "goal_add"  # orch goal add <repo> --prompt|--file
    GOAL_LIST = "goal_list"
    GOAL_SHOW = "goal_show"
    GOAL_CANCEL = "goal_cancel"
    CARD_ADD = "card_add"  # orch card add <goal> --file <cards.json>
    POLICY_DIFF = "policy_diff"
    POLICY_APPLY = "policy_apply"
    PAUSE = "pause"
    STOP = "stop"  # orch stop [--card|--offering|--vendor]
    RESUME = "resume"  # orch resume [--card|--offering|--vendor]
    UNHOLD = "unhold"
    CRED_ADD = "cred_add"  # metadata only; the token goes to the keychain on the CLI side
    OFFERING_ENABLE = "offering_enable"
    OFFERING_DISABLE = "offering_disable"


#: Ops that always need interpretation H before the handler runs (§0 H, §19.3).
ALWAYS_IDENTITY_OPS = frozenset({Op.POLICY_APPLY, Op.UNHOLD})
#: P1a-DEFAULT: ops that need it only in some states, which only the manager knows: ``resume``
#: lifting a full or partial stop (a pause alone needs none, §11.2) and
#: ``offering_enable`` of an offering turned off after a leak (§0 H). The handler
#: answers :attr:`ErrorCode.IDENTITY_REQUIRED` and the server then issues a challenge.
CONDITIONAL_IDENTITY_OPS = frozenset({Op.RESUME, Op.OFFERING_ENABLE})
IDENTITY_OPS = ALWAYS_IDENTITY_OPS | CONDITIONAL_IDENTITY_OPS
#: What a peer without a controlling terminal may call (§2.1, §18.1).
READONLY_OPS = frozenset({Op.STATUS})
#: What a terminal inside an agent host app may call: the status summary, the home
#: board and `orch stop` (owner decision 2, 2026-12-06).
STOP_ONLY_OPS = frozenset({Op.STATUS, Op.TOP, Op.STOP})
#: Result key of ``status``/``top`` for a limited terminal: why the other commands are off.
LIMIT_NOTE_KEY = "limit_ko"

STOP_SCOPES = ("all", "card", "offering", "vendor")
#: `orch cred add <kind>` kinds (§19.3). The manager refuses the ones of later phases.
CRED_KINDS = (
    "claude-setup-token",
    "anthropic-api",
    "gemini-api",
    "openai-api",
    "codex-home",
    "hf-token",
    "webhook",
)


class ErrorCode(StrEnum):
    BAD_REQUEST = "bad_request"
    BAD_VERSION = "bad_version"
    TOO_LARGE = "too_large"
    SECRET_DETECTED = "secret_detected"
    DENIED = "denied"  # peer check deny (§2.1)
    READONLY = "readonly"  # no controlling terminal: status only
    STOP_ONLY = "stop_only"  # terminal inside an agent host app: status, board and stop only
    NO_TTY = "no_tty"  # identity needs a controlling terminal
    IDENTITY_REQUIRED = "identity_required"  # handler: this request needs interpretation H
    IDENTITY_UNAVAILABLE = "identity_unavailable"  # no gate, or the code could not be shown
    CODE_WRONG = "code_wrong"
    CODE_EXPIRED = "code_expired"
    CODE_LOCKED = "code_locked"  # too many wrong codes
    CHALLENGE_UNKNOWN = "challenge_unknown"
    CHALLENGE_MISMATCH = "challenge_mismatch"  # other request or other terminal
    NOT_FOUND = "not_found"
    CONFLICT = "conflict"
    REFUSED = "refused"
    BUSY = "busy"
    INTERNAL = "internal"


#: Error codes of a peer check refusal or limit (§2.1); their message_ko says why.
PEER_REFUSAL_CODES = frozenset({ErrorCode.DENIED, ErrorCode.READONLY, ErrorCode.STOP_ONLY})


class ProtocolError(ValueError):
    """A message that does not follow the protocol. ``message_ko`` is safe to show."""

    def __init__(self, code: ErrorCode, message_ko: str) -> None:
        super().__init__(f"{code}: {message_ko}")
        self.code = ErrorCode(code)
        self.message_ko = message_ko


@dataclass(frozen=True, slots=True)
class Confirm:
    challenge_id: str
    code: str = field(repr=False)


@dataclass(frozen=True, slots=True)
class Request:
    id: str
    op: Op
    args: dict[str, Any]
    confirm: Confirm | None = None
    v: int = PROTOCOL_VERSION


@dataclass(frozen=True, slots=True)
class Error:
    code: str
    message_ko: str


@dataclass(frozen=True, slots=True)
class Challenge:
    challenge_id: str
    expires_at: float
    hint_ko: str


@dataclass(frozen=True, slots=True)
class Response:
    id: str
    ok: bool
    result: dict[str, Any] | None = None
    error: Error | None = None
    challenge: Challenge | None = None


def ok(req_id: str, result: Mapping[str, Any] | None = None) -> Response:
    return Response(id=req_id, ok=True, result=dict(result or {}))


def fail(req_id: str, code: ErrorCode | str, message_ko: str) -> Response:
    return Response(id=req_id, ok=False, error=Error(code=str(code), message_ko=message_ko))


def challenge_response(req_id: str, challenge: Challenge) -> Response:
    return Response(id=req_id, ok=False, challenge=challenge)


def new_request_id() -> str:
    return secrets.token_hex(8)


# --------------------------------------------------------------------------- JSON lines


def _bad(msg: str) -> ProtocolError:
    return ProtocolError(ErrorCode.BAD_REQUEST, msg)


def _no_dups(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for k, v in pairs:
        if k in out:
            raise _bad("같은 항목이 두 번 있습니다")
        out[k] = v
    return out


def _no_constant(name: str) -> Any:
    raise _bad("NaN과 Infinity는 받지 않습니다")


def _loads(line: bytes) -> dict[str, Any]:
    if len(line) > MAX_MESSAGE_BYTES:
        raise ProtocolError(ErrorCode.TOO_LARGE, "메시지가 너무 큽니다")
    try:
        text = line.decode("utf-8")
    except UnicodeDecodeError:
        raise _bad("UTF-8이 아닙니다") from None
    try:
        obj = json.loads(text, object_pairs_hook=_no_dups, parse_constant=_no_constant)
    except ProtocolError:
        raise
    except (ValueError, RecursionError):
        raise _bad("JSON이 아닙니다") from None
    if not isinstance(obj, dict):
        raise _bad("JSON 객체가 아닙니다")
    return obj


def _dump(obj: Mapping[str, Any]) -> bytes:
    data = json.dumps(obj, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
    data += b"\n"
    if len(data) > MAX_MESSAGE_BYTES:
        raise ProtocolError(ErrorCode.TOO_LARGE, "메시지가 너무 큽니다")
    return data


def encode_request(req: Request) -> bytes:
    obj: dict[str, Any] = {"v": req.v, "id": req.id, "op": req.op.value, "args": req.args}
    if req.confirm is not None:
        obj["confirm"] = {"challenge_id": req.confirm.challenge_id, "code": req.confirm.code}
    return _dump(obj)


def encode_response(resp: Response) -> bytes:
    obj: dict[str, Any] = {"v": PROTOCOL_VERSION, "id": resp.id, "ok": resp.ok}
    if resp.ok:
        obj["result"] = resp.result or {}
    elif resp.challenge is not None:
        c = resp.challenge
        obj["challenge"] = {"challenge_id": c.challenge_id, "expires_at": c.expires_at, "hint_ko": c.hint_ko}
    else:
        e = resp.error or Error(code=ErrorCode.INTERNAL.value, message_ko="알 수 없는 오류입니다")
        obj["error"] = {"code": e.code, "message_ko": e.message_ko}
    return _dump(obj)


_REQ_ID_RE = re.compile(r"^[A-Za-z0-9_.:-]{1,64}$")
_CHALLENGE_ID_RE = re.compile(r"^[A-Za-z0-9_-]{8,64}$")
_CODE_MAX = 32


def _check_version(obj: Mapping[str, Any]) -> None:
    v = obj.get("v")
    if type(v) is not int or v != PROTOCOL_VERSION:
        raise ProtocolError(
            ErrorCode.BAD_VERSION, f"프로토콜 버전이 맞지 않습니다 (필요: {PROTOCOL_VERSION})"
        )


def _check_req_id(value: Any) -> str:
    if not isinstance(value, str) or not _REQ_ID_RE.match(value):
        raise _bad("요청 id가 올바르지 않습니다")
    return value


def _check_confirm(value: Any) -> Confirm:
    if not isinstance(value, dict) or set(value) != {"challenge_id", "code"}:
        raise _bad("confirm에는 challenge_id와 code만 둡니다")
    cid, code = value["challenge_id"], value["code"]
    if not isinstance(cid, str) or not _CHALLENGE_ID_RE.match(cid):
        raise _bad("challenge_id가 올바르지 않습니다")
    if not isinstance(code, str) or not code or len(code) > _CODE_MAX or not code.isprintable():
        raise _bad("확인 코드 꼴이 아닙니다")
    return Confirm(challenge_id=cid, code=code)


def _build_request(req_id: Any, op: Any, args: Any, confirm: Any) -> Request:
    rid = _check_req_id(req_id)
    try:
        op_ = Op(op)
    except ValueError:
        raise _bad("모르는 동작입니다") from None
    if not isinstance(args, dict):
        raise _bad("args는 JSON 객체여야 합니다")
    norm = validate_args(op_, args)
    conf = None
    if confirm is not None:
        if op_ not in IDENTITY_OPS:
            raise _bad("이 동작에는 확인 코드가 필요 없습니다")
        conf = _check_confirm(confirm)
    return Request(id=rid, op=op_, args=norm, confirm=conf)


def decode_request(line: bytes) -> Request:
    """Parse and validate one request line. Raises :class:`ProtocolError`."""
    obj = _loads(line)
    extra = set(obj) - {"v", "id", "op", "args", "confirm"}
    if extra:
        raise _bad("모르는 항목이 있습니다")
    _check_version(obj)
    if "id" not in obj or "op" not in obj:
        raise _bad("id와 op가 필요합니다")
    return _build_request(obj["id"], obj["op"], obj.get("args", {}), obj.get("confirm"))


def make_request(
    op: Op | str,
    args: Mapping[str, Any] | None = None,
    *,
    confirm: Confirm | None = None,
    req_id: str | None = None,
) -> Request:
    """Build a validated request (the client checks before it sends)."""
    conf = None if confirm is None else {"challenge_id": confirm.challenge_id, "code": confirm.code}
    return _build_request(req_id or new_request_id(), op, dict(args or {}), conf)


def decode_response(line: bytes) -> Response:
    """Parse and validate one response line. Raises :class:`ProtocolError`."""
    obj = _loads(line)
    if set(obj) - {"v", "id", "ok", "result", "error", "challenge"}:
        raise _bad("응답에 모르는 항목이 있습니다")
    _check_version(obj)
    rid = _check_req_id(obj.get("id"))
    okv = obj.get("ok")
    if not isinstance(okv, bool):
        raise _bad("응답의 ok가 참/거짓이 아닙니다")
    present = [k for k in ("result", "error", "challenge") if k in obj]
    if okv:
        if present != ["result"] or not isinstance(obj["result"], dict):
            raise _bad("성공 응답에는 result 객체만 둡니다")
        return Response(id=rid, ok=True, result=obj["result"])
    if present == ["error"]:
        e = obj["error"]
        if (
            not isinstance(e, dict)
            or set(e) != {"code", "message_ko"}
            or not all(isinstance(e[k], str) for k in e)
        ):
            raise _bad("오류 응답 꼴이 아닙니다")
        return Response(id=rid, ok=False, error=Error(code=e["code"], message_ko=e["message_ko"]))
    if present == ["challenge"]:
        c = obj["challenge"]
        if not isinstance(c, dict) or set(c) != {"challenge_id", "expires_at", "hint_ko"}:
            raise _bad("확인 요청 꼴이 아닙니다")
        cid, exp, hint = c["challenge_id"], c["expires_at"], c["hint_ko"]
        if not isinstance(cid, str) or not _CHALLENGE_ID_RE.match(cid):
            raise _bad("challenge_id가 올바르지 않습니다")
        if isinstance(exp, bool) or not isinstance(exp, int | float) or not isinstance(hint, str):
            raise _bad("확인 요청 꼴이 아닙니다")
        return Response(id=rid, ok=False, challenge=Challenge(cid, float(exp), hint))
    raise _bad("실패 응답에는 error나 challenge 하나만 둡니다")


# --------------------------------------------------------------------------- args

_MISSING: Any = object()
Check = Callable[[str, Any], Any]


@dataclass(frozen=True, slots=True)
class _F:
    check: Check
    required: bool = False
    default: Any = _MISSING


def _id_check(*kinds: ids.Kind) -> Check:
    shapes = ", ".join(ids.format_id(k, 1) for k in kinds)

    def check(name: str, value: Any) -> str:
        if isinstance(value, str):
            for k in kinds:
                if ids.is_id(value, k):
                    return value
        raise _bad(f"{name}: {shapes} 꼴의 id가 아닙니다")

    return check


def _enum_check(values: tuple[str, ...]) -> Check:
    def check(name: str, value: Any) -> str:
        if not isinstance(value, str) or value not in values:
            raise _bad(f"{name}: {', '.join(values)} 중 하나여야 합니다")
        return value

    return check


def _bool_check(name: str, value: Any) -> bool:
    if not isinstance(value, bool):
        raise _bad(f"{name}: true 또는 false여야 합니다")
    return value


def _int_check(lo: int, hi: int) -> Check:
    def check(name: str, value: Any) -> int:
        if type(value) is not int or not lo <= value <= hi:
            raise _bad(f"{name}: {lo}~{hi} 사이 정수여야 합니다")
        return value

    return check


def _secret_check(name: str, text: str) -> None:
    if redact.find(text):
        raise ProtocolError(
            ErrorCode.SECRET_DETECTED,
            f"{name}: 비밀값처럼 보이는 글이 있어 받지 않았습니다. 자격증명은 설정에서 넣으세요",
        )


def _text_check(max_chars: int, *, multiline: bool) -> Check:
    """Free text written by the person. Kept verbatim (§18.1), but no NUL, no control
    characters other than tab and newlines (multiline only), and no secrets.

    P1a-DEFAULT: the §18.1 secret check of the input box applies to every free-text
    arg on the socket too, so a token pasted into `orch goal add` never reaches the DB."""

    def check(name: str, value: Any) -> str:
        if not isinstance(value, str) or not value.strip():
            raise _bad(f"{name}: 빈 글입니다")
        if len(value) > max_chars:
            raise _bad(f"{name}: {max_chars}자를 넘습니다")
        allowed = "\t\n\r" if multiline else ""
        if any((ord(c) < 0x20 and c not in allowed) or ord(c) == 0x7F for c in value):
            raise _bad(f"{name}: 제어 문자가 있습니다")
        _secret_check(name, value)
        return value

    return check


_NAME_RE = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")
#: "<harness>.<route>.<model_alias>.<effort>" (orch.model.Offering.make_id).
_OFFERING_RE = re.compile(r"^[a-z][a-z0-9_]{0,31}\.[a-z][a-z0-9_]{0,31}\.[A-Za-z0-9_-]{1,64}\.[a-z]{1,16}$")
_HASH_RE = re.compile(r"^[0-9a-f]{64}$")
_PATH_MAX = 4096


def _name_check(name: str, value: Any) -> str:
    if not isinstance(value, str) or not _NAME_RE.match(value):
        raise _bad(f"{name}: 영문·숫자·._- 64자 이하 이름이어야 합니다")
    _secret_check(name, value)
    return value


def _offering_check(name: str, value: Any) -> str:
    if not isinstance(value, str) or not _OFFERING_RE.match(value):
        raise _bad(f"{name}: offering id(하네스.경로.별칭.effort) 꼴이 아닙니다")
    return value


def _hash_check(name: str, value: Any) -> str:
    if not isinstance(value, str) or not _HASH_RE.match(value):
        raise _bad(f"{name}: sha256 16진수 64자가 아닙니다")
    return value


def _repo_check(name: str, value: Any) -> str:
    """A repo id (R1) or an absolute path; the CLI resolves relative paths first."""
    if isinstance(value, str) and ids.is_id(value, ids.Kind.REPO):
        return value
    if (
        isinstance(value, str)
        and value.startswith("/")
        and len(value) <= _PATH_MAX
        and value.isprintable()
        and "\x00" not in value
    ):
        return value
    raise _bad(f"{name}: 저장소 id(R1)나 절대 경로가 아닙니다")


def _scope_target(op: Op, args: dict[str, Any]) -> dict[str, Any]:
    """stop/resume: a full stop has no target; a partial one names exactly one (§11.2)."""
    scope = args["scope"]
    target = args.get("target")
    if scope == "all":
        if target is not None:
            raise _bad("전체 범위에는 대상을 적지 않습니다")
        return {"scope": "all"}
    if target is None:
        raise _bad(f"{scope} 범위에는 대상이 필요합니다")
    if scope == "card":
        target = _id_check(ids.Kind.CARD)("target", target)
    elif scope == "offering":
        target = _offering_check("target", target)
    else:
        target = _enum_check(VENDORS)("target", target)
    return {"scope": scope, "target": target}


def _any_target(name: str, value: Any) -> Any:
    return value  # checked together with scope in _scope_target


_EVENT_LEVELS = ("info", "warn", "high")
_GOAL_STATES = tuple(s.value for s in GoalState)

_SPECS: dict[Op, dict[str, _F]] = {
    Op.STATUS: {},
    Op.TOP: {},
    Op.EVENTS: {
        "since_id": _F(_id_check(ids.Kind.EVENT)),
        "level": _F(_enum_check(_EVENT_LEVELS)),
        "limit": _F(_int_check(1, 1000)),
    },
    Op.LOG_ATTEMPT: {"attempt_id": _F(_id_check(ids.Kind.ATTEMPT), required=True)},
    Op.GOAL_ADD: {
        "repo": _F(_repo_check, required=True),
        # P1a-DEFAULT: the CLI reads --file itself and sends the text as prompt.
        "prompt": _F(_text_check(20_000, multiline=True), required=True),
        "milestone": _F(_text_check(200, multiline=False)),
    },
    Op.GOAL_LIST: {"state": _F(_enum_check(_GOAL_STATES))},
    Op.GOAL_SHOW: {"goal_id": _F(_id_check(ids.Kind.GOAL), required=True)},
    Op.GOAL_CANCEL: {"goal_id": _F(_id_check(ids.Kind.GOAL), required=True)},
    Op.CARD_ADD: {
        "goal_id": _F(_id_check(ids.Kind.GOAL), required=True),
        # The card file text as read by the CLI; parsed by orch.cards in the manager.
        "cards_json": _F(_text_check(MAX_MESSAGE_BYTES, multiline=True), required=True),
    },
    Op.POLICY_DIFF: {},
    # P1a-DEFAULT: apply names the ApplyPlan.hash that policy_diff showed, so the
    # person applies exactly the files they saw (a later edit gives a CONFLICT).
    Op.POLICY_APPLY: {"plan_hash": _F(_hash_check, required=True)},
    Op.PAUSE: {},
    Op.STOP: {"scope": _F(_enum_check(STOP_SCOPES), default="all"), "target": _F(_any_target)},
    Op.RESUME: {"scope": _F(_enum_check(STOP_SCOPES), default="all"), "target": _F(_any_target)},
    Op.UNHOLD: {
        "target": _F(_id_check(ids.Kind.LINEAGE, ids.Kind.CARD), required=True),
        "note": _F(_text_check(500, multiline=False)),
        # DN-02: release a card-problem hold although nothing changed (needs a note).
        "force": _F(_bool_check),
    },
    # Metadata only: the token never crosses the socket (§19.3 `orch cred add`).
    Op.CRED_ADD: {
        "kind": _F(_enum_check(CRED_KINDS), required=True),
        "name": _F(_name_check),
        "vm": _F(_name_check),
        # DN-11: when the token was issued (epoch s; default: now), and "only": "issued_at"
        # for a token of unknown age (just that date, no new token).
        "issued_at": _F(_int_check(0, 2**33)),
        "only": _F(_enum_check(("issued_at",))),
    },
    Op.OFFERING_ENABLE: {"offering_id": _F(_offering_check, required=True)},
    Op.OFFERING_DISABLE: {
        "offering_id": _F(_offering_check, required=True),
        "reason": _F(_text_check(200, multiline=False)),
    },
}


def validate_args(op: Op | str, args: Mapping[str, Any]) -> dict[str, Any]:
    """Check ``args`` for ``op`` and return them normalized (defaults filled in).

    The normalized form is what identity challenges bind to, so a client that
    resends the same request gets the same :func:`request_hash`.
    """
    op = Op(op)
    spec = _SPECS[op]
    if not isinstance(args, Mapping):
        raise _bad("args는 JSON 객체여야 합니다")
    unknown = sorted(set(args) - set(spec))
    if unknown:
        raise _bad(f"모르는 인자입니다: {', '.join(unknown)[:200]}")
    out: dict[str, Any] = {}
    for name, f in spec.items():
        if name in args and args[name] is not None:
            out[name] = f.check(name, args[name])
        elif f.default is not _MISSING:
            out[name] = f.default
        elif f.required:
            raise _bad(f"{name}: 빠졌습니다")
    if op in (Op.STOP, Op.RESUME):
        out = _scope_target(op, out)
    return out


def request_hash(op: Op | str, args: Mapping[str, Any]) -> str:
    """sha256 of the canonical (op, normalized args): what a challenge is bound to."""
    canon = json.dumps([Op(op).value, dict(args)], sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(canon.encode("utf-8")).hexdigest()


def describe_ko(op: Op | str, args: Mapping[str, Any]) -> str:
    """Short Korean label of a request for confirmations and the terminal code line.

    Built only from the op and validated ids or config names, never from free text.
    """
    op = Op(op)
    if op is Op.POLICY_APPLY:
        return "제어 파일 반영"
    if op is Op.UNHOLD:
        forced = " (바뀐 것 없이 강제)" if args.get("force") is True else ""
        return f"보류 해제 {args.get('target', '')}{forced}".strip()
    if op is Op.OFFERING_ENABLE:
        return f"offering 다시 켜기 {args.get('offering_id', '')}".strip()
    if op in (Op.STOP, Op.RESUME):
        verb = "정지" if op is Op.STOP else "재개"
        scope, target = args.get("scope", "all"), args.get("target")
        if scope == "all":
            return "전체 정지" if op is Op.STOP else "전체 정지·일시정지 풀고 재개"
        label = {"card": "카드", "offering": "offering", "vendor": "회사"}.get(scope, scope)
        return f"{label} {target} {verb}"
    return {
        Op.STATUS: "상태 보기",
        Op.TOP: "상태판 보기",
        Op.EVENTS: "이벤트 보기",
        Op.LOG_ATTEMPT: "시도 로그 보기",
        Op.GOAL_ADD: "새 목표 넣기",
        Op.GOAL_LIST: "목표 목록",
        Op.GOAL_SHOW: "목표 보기",
        Op.GOAL_CANCEL: f"목표 취소 {args.get('goal_id', '')}".strip(),
        Op.CARD_ADD: f"카드 파일 넣기 {args.get('goal_id', '')}".strip(),
        Op.POLICY_DIFF: "제어 파일 바뀐 내용 보기",
        Op.PAUSE: "큐 일시정지",
        Op.CRED_ADD: "자격증명 등록",
        Op.OFFERING_DISABLE: f"offering 끄기 {args.get('offering_id', '')}".strip(),
    }[op]
