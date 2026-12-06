"""orch.human.protocol: JSON lines, size cap, strict per-op args, request hash."""

from __future__ import annotations

import json

import pytest

from orch.human import protocol as p
from orch.human.protocol import ErrorCode, Op, ProtocolError

FAKE_TOKEN = "sk-ant-oat01-" + "Zq9x" * 10  # shape of a token, not a real one
OFFERING = "claude.claude_plan.default.high"


def line(obj) -> bytes:
    return json.dumps(obj, ensure_ascii=False).encode() + b"\n"


def req(op, args=None, **extra) -> bytes:
    obj = {"v": 1, "id": "r1", "op": op, "args": args if args is not None else {}}
    obj.update(extra)
    return line(obj)


def err_code(fn, *a) -> ErrorCode:
    with pytest.raises(ProtocolError) as ei:
        fn(*a)
    return ei.value.code


# --------------------------------------------------------------------------- framing


def test_round_trip_request_and_response():
    r = p.make_request(Op.UNHOLD, {"target": "L42", "note": "확인함"}, req_id="abc")
    back = p.decode_request(p.encode_request(r))
    assert back == r
    resp = p.ok("abc", {"n": 1, "text": "한글"})
    assert p.decode_response(p.encode_response(resp)) == resp
    e = p.fail("abc", ErrorCode.REFUSED, "안 됩니다")
    assert p.decode_response(p.encode_response(e)) == e
    ch = p.challenge_response("abc", p.Challenge("ch_12345678", 1000.5, "보류 해제 L42"))
    assert p.decode_response(p.encode_response(ch)) == ch


def test_encoded_line_is_one_json_line():
    data = p.encode_request(p.make_request(Op.GOAL_ADD, {"repo": "R1", "prompt": "첫 줄\n둘째 줄"}))
    assert data.endswith(b"\n") and data.count(b"\n") == 1


@pytest.mark.parametrize(
    "raw, code",
    [
        (b"not json\n", ErrorCode.BAD_REQUEST),
        (b"[1,2]\n", ErrorCode.BAD_REQUEST),
        (b'{"v":1,"v":1,"id":"a","op":"status"}\n', ErrorCode.BAD_REQUEST),
        (b'{"v":1,"id":"a","op":"events","args":{"limit":NaN}}\n', ErrorCode.BAD_REQUEST),
        (b"\xff\xfe\n", ErrorCode.BAD_REQUEST),
        (b'{"v":2,"id":"a","op":"status"}\n', ErrorCode.BAD_VERSION),
        (b'{"v":true,"id":"a","op":"status"}\n', ErrorCode.BAD_VERSION),
        (b'{"id":"a","op":"status"}\n', ErrorCode.BAD_VERSION),
        (b'{"v":1,"op":"status"}\n', ErrorCode.BAD_REQUEST),
        (b'{"v":1,"id":"a b","op":"status"}\n', ErrorCode.BAD_REQUEST),
        (b'{"v":1,"id":"a","op":"rm_rf"}\n', ErrorCode.BAD_REQUEST),
        (b'{"v":1,"id":"a","op":"status","extra":1}\n', ErrorCode.BAD_REQUEST),
        (b'{"v":1,"id":"a","op":"status","args":[]}\n', ErrorCode.BAD_REQUEST),
    ],
)
def test_bad_frames(raw, code):
    assert err_code(p.decode_request, raw) is code


def test_size_cap():
    big = req("goal_add", {"repo": "R1", "prompt": "x" * (p.MAX_MESSAGE_BYTES + 10)})
    assert err_code(p.decode_request, big) is ErrorCode.TOO_LARGE
    with pytest.raises(ProtocolError) as ei:
        p.encode_response(p.ok("a", {"blob": "y" * p.MAX_MESSAGE_BYTES}))
    assert ei.value.code is ErrorCode.TOO_LARGE


# --------------------------------------------------------------------------- args


GOOD = [
    ("status", {}),
    ("top", {}),
    ("events", {"since_id": "E3", "level": "warn", "limit": 50}),
    ("log_attempt", {"attempt_id": "A221"}),
    ("goal_add", {"repo": "/work/example", "prompt": "로그인 고치기", "milestone": "m1"}),
    ("goal_add", {"repo": "R2", "prompt": "x"}),
    ("goal_list", {"state": "needs_cards"}),
    ("goal_show", {"goal_id": "G3"}),
    ("goal_cancel", {"goal_id": "G3"}),
    ("card_add", {"goal_id": "G3", "cards_json": '{"cards": []}'}),
    ("policy_diff", {}),
    ("policy_apply", {"plan_hash": "a" * 64}),
    ("pause", {}),
    ("stop", {}),
    ("stop", {"scope": "card", "target": "C00123"}),
    ("stop", {"scope": "offering", "target": OFFERING}),
    ("stop", {"scope": "vendor", "target": "google"}),
    ("resume", {"scope": "all"}),
    ("unhold", {"target": "L42"}),
    ("unhold", {"target": "C00007", "note": "봤음"}),
    ("cred_add", {"kind": "claude-setup-token", "name": "main"}),
    ("offering_enable", {"offering_id": OFFERING}),
    ("offering_disable", {"offering_id": OFFERING, "reason": "잠시 끔"}),
]


@pytest.mark.parametrize("op, args", GOOD)
def test_good_args(op, args):
    r = p.decode_request(req(op, args))
    assert r.op == op


BAD = [
    ("status", {"x": 1}),
    ("events", {"since_id": "A1"}),
    ("events", {"limit": 0}),
    ("events", {"limit": True}),
    ("events", {"level": "urgent"}),
    ("log_attempt", {}),
    ("log_attempt", {"attempt_id": "C00001"}),
    ("goal_add", {"repo": "relative/path", "prompt": "x"}),
    ("goal_add", {"repo": "R1", "prompt": "   "}),
    ("goal_add", {"repo": "R1", "prompt": "a\x1b[31mb"}),
    ("goal_add", {"repo": "R1", "prompt": "x", "milestone": "two\nlines"}),
    ("goal_add", {"repo": "R1", "prompt": "x", "allow_se4": ["deploy"]}),
    ("goal_show", {"goal_id": "G0"}),
    ("goal_cancel", {"goal_id": "L1"}),
    ("card_add", {"goal_id": "G1"}),
    ("policy_apply", {}),
    ("policy_apply", {"plan_hash": "XYZ"}),
    ("stop", {"scope": "all", "target": "C00001"}),
    ("stop", {"scope": "card"}),
    ("stop", {"scope": "card", "target": "C1"}),
    ("stop", {"scope": "card", "target": "L1"}),
    ("stop", {"scope": "offering", "target": "not an offering"}),
    ("stop", {"scope": "vendor", "target": "openai"}),
    ("stop", {"scope": "commander"}),
    ("resume", {"scope": "card", "target": "G1"}),
    ("unhold", {}),
    ("unhold", {"target": "A1"}),
    ("unhold", {"target": "L1", "note": "x" * 501}),
    ("cred_add", {"kind": "claude-setup-token", "token": "abc"}),
    ("cred_add", {"kind": "password"}),
    ("offering_enable", {"offering_id": "claude"}),
]


@pytest.mark.parametrize("op, args", BAD)
def test_bad_args(op, args):
    assert err_code(p.decode_request, req(op, args)) is ErrorCode.BAD_REQUEST


@pytest.mark.parametrize(
    "op, args",
    [
        ("goal_add", {"repo": "R1", "prompt": f"키는 {FAKE_TOKEN} 이거"}),
        ("card_add", {"goal_id": "G1", "cards_json": json.dumps({"note": FAKE_TOKEN})}),
        ("unhold", {"target": "L1", "note": FAKE_TOKEN}),
        ("cred_add", {"kind": "claude-setup-token", "name": FAKE_TOKEN[:60]}),
    ],
)
def test_secrets_refused_and_not_echoed(op, args):
    with pytest.raises(ProtocolError) as ei:
        p.decode_request(req(op, args))
    assert ei.value.code is ErrorCode.SECRET_DETECTED
    assert FAKE_TOKEN[:20] not in ei.value.message_ko
    assert FAKE_TOKEN[:20] not in str(ei.value)


def test_stop_scope_defaults_to_all_and_hash_is_stable():
    a = p.make_request(Op.STOP, {})
    b = p.make_request(Op.STOP, {"scope": "all"})
    assert a.args == b.args == {"scope": "all"}
    assert p.request_hash(Op.STOP, a.args) == p.request_hash(Op.STOP, b.args)
    h1 = p.request_hash(Op.UNHOLD, {"target": "L1"})
    assert h1 != p.request_hash(Op.UNHOLD, {"target": "L2"})
    assert h1 != p.request_hash(Op.RESUME, {"scope": "all"})
    assert p.request_hash(Op.UNHOLD, {"note": "x", "target": "L1"}) == p.request_hash(
        Op.UNHOLD, {"target": "L1", "note": "x"}
    )


def test_confirm_only_for_identity_ops():
    confirm = {"challenge_id": "abcdefgh12", "code": "ACDE34"}
    r = p.decode_request(req("unhold", {"target": "L1"}, confirm=confirm))
    assert r.confirm == p.Confirm("abcdefgh12", "ACDE34")
    assert "ACDE34" not in repr(r)
    assert err_code(p.decode_request, req("pause", {}, confirm=confirm)) is ErrorCode.BAD_REQUEST
    bad = {"challenge_id": "short", "code": "ACDE34"}
    assert err_code(p.decode_request, req("unhold", {"target": "L1"}, confirm=bad)) is ErrorCode.BAD_REQUEST
    extra = {**confirm, "x": 1}
    assert err_code(p.decode_request, req("unhold", {"target": "L1"}, confirm=extra)) is ErrorCode.BAD_REQUEST


def test_identity_op_sets():
    assert p.ALWAYS_IDENTITY_OPS == {Op.POLICY_APPLY, Op.UNHOLD}
    assert Op.RESUME in p.IDENTITY_OPS and Op.PAUSE not in p.IDENTITY_OPS
    assert Op.STOP not in p.IDENTITY_OPS
    assert p.READONLY_OPS == {Op.STATUS}


def test_stop_only_ops_and_refusal_codes():
    # A terminal inside an agent host app: status, board and stop, nothing that needs identity.
    assert p.STOP_ONLY_OPS == {Op.STATUS, Op.TOP, Op.STOP}
    assert p.READONLY_OPS <= p.STOP_ONLY_OPS and not p.STOP_ONLY_OPS & p.IDENTITY_OPS
    assert p.PEER_REFUSAL_CODES == {ErrorCode.DENIED, ErrorCode.READONLY, ErrorCode.STOP_ONLY}
    assert "stop_only" in p.PEER_REFUSAL_CODES  # plain strings from decoded responses match


@pytest.mark.parametrize(
    "raw",
    [
        b'{"v":1,"id":"a","ok":true}\n',
        b'{"v":1,"id":"a","ok":true,"result":{},"error":{"code":"x","message_ko":"y"}}\n',
        b'{"v":1,"id":"a","ok":false}\n',
        b'{"v":1,"id":"a","ok":false,"error":{"code":"x"}}\n',
        b'{"v":1,"id":"a","ok":false,"challenge":{"challenge_id":"abcdefgh","expires_at":"soon","hint_ko":""}}\n',
        b'{"v":1,"id":"a","ok":"yes","result":{}}\n',
        b'{"v":1,"id":"a","ok":true,"result":{},"code":"ACDE34"}\n',
    ],
)
def test_bad_responses(raw):
    with pytest.raises(ProtocolError):
        p.decode_response(raw)


def test_describe_ko_uses_only_ops_and_ids():
    assert p.describe_ko(Op.UNHOLD, {"target": "L42", "note": "<script>"}) == "보류 해제 L42"
    assert p.describe_ko(Op.RESUME, {"scope": "all"}) == "전체 정지·일시정지 풀고 재개"
    assert p.describe_ko(Op.RESUME, {"scope": "card", "target": "C00001"}) == "카드 C00001 재개"
    assert p.describe_ko(Op.POLICY_APPLY, {"plan_hash": "a" * 64}) == "제어 파일 반영"
    for op in Op:
        assert p.describe_ko(op, {})
