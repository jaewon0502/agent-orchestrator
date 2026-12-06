"""Tests for orch.redact (DESIGN §6.4).

Token-shaped strings are generated at run time from a seeded RNG, so this
file holds no literal secret-shaped values and the tests stay deterministic.
"""

from __future__ import annotations

import json
import random
import string

import pytest

from orch.redact import DEFAULT, REGISTERED, Finding, Redactor, find, fingerprint, redact, redact_obj

_RNG = random.Random(6400)
B62 = string.ascii_letters + string.digits
B64URL = B62 + "-_"


def rnd(n: int, alphabet: str = B62) -> str:
    return "".join(_RNG.choice(alphabet) for _ in range(n))


TOKENS = {
    "anthropic_oauth_token": "sk-ant-" + "oat01-" + rnd(95, B64URL),
    "anthropic_api_key": "sk-ant-" + "api03-" + rnd(93, B64URL) + "AA",
    "anthropic_key": "sk-ant-" + "sid01-" + rnd(40, B64URL),
    "openai_project_key": "sk-" + "proj-" + rnd(120, B64URL),
    "openai_service_account_key": "sk-" + "svcacct-" + rnd(100, B64URL),
    "openai_key": "sk-" + rnd(20) + "T3Blbk" + "FJ" + rnd(20),
    "huggingface_token": "hf" + "_" + rnd(34),
    "github_token": "gh" + "p_" + rnd(36),
    "github_pat": "github" + "_pat_" + rnd(22) + "_" + rnd(59),
    "aws_access_key_id": "AK" + "IA" + rnd(16, string.ascii_uppercase + string.digits),
    "google_api_key": "AI" + "za" + rnd(35, B64URL),
    "google_access_token": "ya" + "29." + rnd(120, B64URL),
    "google_refresh_token": "1//" + "0" + rnd(60, B64URL),
}


@pytest.mark.parametrize("kind", sorted(TOKENS))
def test_each_kind_found_and_redacted(kind: str):
    tok = TOKENS[kind]
    text = f"line before\nvalue={tok} trailing words.\n"
    fs = find(text)
    assert [f.kind for f in fs] == [kind]
    assert text[fs[0].start : fs[0].end] == tok
    out = redact(text)
    assert tok not in out
    assert out == f"line before\nvalue=[REDACTED:{kind}] trailing words.\n"


@pytest.mark.parametrize("kind", sorted(TOKENS))
def test_kinds_inside_json_and_quotes(kind: str):
    tok = TOKENS[kind]
    line = json.dumps({"type": "assistant", "message": {"content": [{"text": f'export X="{tok}"'}]}})
    assert tok not in redact(line)


def test_github_variants():
    for prefix in ("gho_", "ghs_", "ghu_", "ghr_"):
        tok = prefix + rnd(36)
        assert [f.kind for f in find(f"token {tok}")] == ["github_token"]
    assert [f.kind for f in find("ASIA" + rnd(16, string.ascii_uppercase + string.digits))] == [
        "aws_access_key_id"
    ]


def test_authorization_headers():
    bearer = rnd(48, B64URL + ".")
    for text in (
        f"Authorization: Bearer {bearer}",
        f"authorization: bearer {bearer}",
        f'{{"Authorization": "Bearer {bearer}"}}',
        f"curl -H 'Authorization: Bearer {bearer}' https://example.invalid",
        f"Proxy-Authorization: Basic {rnd(40, B62 + '+/')}==",
    ):
        out = redact(text)
        assert bearer not in out
        assert "[REDACTED:" in out, text
        assert "Authorization" in out or "authorization" in out  # header name stays visible


def test_header_with_vendor_token_gets_vendor_kind():
    tok = TOKENS["anthropic_oauth_token"]
    fs = find(f"Authorization: Bearer {tok}")
    assert [f.kind for f in fs] == ["anthropic_oauth_token"]


def test_secret_fields():
    val = rnd(40)
    for text in (
        f'"access_token": "{val}"',
        f"refresh_token={val}",
        f"x-api-key: {val}",
        f"MY_SERVICE_API_KEY={val}",
        f'"client_secret":"{val}"',
    ):
        assert val not in redact(text), text


@pytest.mark.parametrize(
    "text",
    [
        "The risk-ant-colony model asks: task-ant-scheduler is fine.",
        "from huggingface_hub import hf_hub_download; HF_TOKEN = os.environ['HF_TOKEN']",
        "hf_transfer_enabled_for_large_files = True",
        "use ghp_token and gho_ only as names; sk-proj-name; github_pat_scopes_for_repository_access",
        "AKIA is a prefix; AIza is a prefix; ya29. is a prefix",
        "x = 1//0  # floor division",
        'headers = {"Authorization": f"Bearer {token}"}',
        "Authorization: Bearer $ANTHROPIC_AUTH_TOKEN",
        "Authorization: Bearer <token>",
        "Authorization: Bearer YOUR_ACCESS_TOKEN_HERE",
        "access_token = response.json()['access_token']",
        "refresh_token: Optional[str] = None",
        "api_key=settings.ANTHROPIC_API_KEY_FROM_ENVIRONMENT",
        "access_token = oauth2AccessTokenProvider.get()",
        "password: correct horse battery staple",
        '{"session_id": "123e4567-e89b-12d3-a456-426614174000",'
        ' "uuid": "9f0c2b6e-1d2a-4c5b-8e7f-0a1b2c3d4e5f"}',
        "commit 3f2a9c1e5b7d8f0a2c4e6b8d0f1a3c5e7b9d1f2a\nAuthor: someone",
        "작업자가 sk-ant- 접두사를 출력하면 패턴으로 잡는다. Bearer 토큰도 마찬가지다.",
        "The bearer of this message carries the authorization letter.",
        "sha256:0123456789abcdef is a fingerprint, not a secret",
    ],
)
def test_no_false_positives(text: str):
    assert find(text) == []
    assert redact(text) == text


def test_registered_secret_exact_match():
    secret = "opaque-" + rnd(30)
    r = Redactor([secret])
    text = f"a {secret} b {secret}"
    fs = r.find(text)
    assert [(f.kind, f.registered) for f in fs] == [(REGISTERED, True), (REGISTERED, True)]
    assert r.redact(text) == "a [REDACTED:registered] b [REDACTED:registered]"
    assert fs[0].fingerprint == fingerprint(secret)
    # The pattern-only redactor does not know it.
    assert DEFAULT.find(text) == []


def test_registered_secret_that_also_matches_a_pattern_keeps_vendor_kind():
    tok = TOKENS["anthropic_api_key"]
    fs = Redactor([tok]).find(f"key {tok}")
    assert [(f.kind, f.registered) for f in fs] == [("anthropic_api_key", True)]
    assert [f.registered for f in DEFAULT.find(f"key {tok}")] == [False]


def test_known_fingerprint_marks_pattern_hit_registered():
    tok = TOKENS["huggingface_token"]
    r = Redactor(known_fingerprints=[fingerprint(tok)])
    other = "hf" + "_" + rnd(34)
    fs = r.find(f"{tok} {other}")
    assert [(f.kind, f.registered) for f in fs] == [("huggingface_token", True), ("huggingface_token", False)]


def test_fingerprint_and_repr_hold_no_secret():
    secret = "opaque-" + rnd(30)
    fp = fingerprint(secret)
    assert fp.startswith("sha256:") and len(fp) == len("sha256:") + 16
    assert secret not in fp
    r = Redactor([secret])
    assert secret not in repr(r)
    f = r.find(secret)[0]
    assert secret not in repr(f)
    assert f == Finding(REGISTERED, 0, len(secret), registered=True)


def test_short_registered_secret_rejected_without_echo():
    with pytest.raises(ValueError) as e:
        Redactor(["abc123"])
    assert "abc123" not in str(e.value)


def test_overlaps_merge_into_one_finding():
    tok = TOKENS["google_access_token"]
    text = f'{{"access_token": "{tok}", "expires_in": 3599}}'
    fs = find(text)
    assert [f.kind for f in fs] == ["google_access_token"]
    assert redact(text) == '{"access_token": "[REDACTED:google_access_token]", "expires_in": 3599}'


def test_redact_obj_recurses_and_masks_sensitive_keys():
    tok = TOKENS["github_token"]
    opaque = rnd(10, string.ascii_lowercase)  # no pattern would match this
    obj = {
        "type": "user",
        "n": 3,
        "ok": True,
        "none": None,
        "items": [f"push with {tok}", ("tuple", tok)],
        "headers": {"x-api-key": opaque, "Authorization": "Bearer PLACEHOLDER_VALUE", "accept": "json"},
        tok: "key holding a token",
    }
    out = redact_obj(obj)
    dumped = json.dumps(out)
    assert tok not in dumped and opaque not in dumped
    assert out["n"] == 3 and out["ok"] is True and out["none"] is None
    assert out["items"][0] == "push with [REDACTED:github_token]"
    assert out["items"][1] == ("tuple", "[REDACTED:github_token]")
    assert out["headers"]["x-api-key"] == "[REDACTED:sensitive_field]"
    assert out["headers"]["Authorization"] == "[REDACTED:sensitive_field]"
    assert out["headers"]["accept"] == "json"
    assert "[REDACTED:github_token]" in out
    # The input is not modified.
    assert obj["items"][0] == f"push with {tok}"


def test_redact_obj_jsonl_roundtrip():
    tok = TOKENS["anthropic_oauth_token"]
    lines = [
        json.dumps({"type": "system", "subtype": "init", "apiKeySource": "none"}),
        json.dumps({"type": "result", "result": f"env had CLAUDE_CODE_OAUTH_TOKEN={tok}"}),
    ]
    out = [json.dumps(redact_obj(json.loads(ln))) for ln in lines]
    assert out[0] == lines[0]
    assert tok not in out[1] and "[REDACTED:anthropic_oauth_token]" in out[1]


def test_large_text_is_fast():
    import time

    blob = ("ordinary log line with words and numbers 12345 and paths /usr/bin/env\n" * 20000) + TOKENS[
        "github_pat"
    ]
    t0 = time.monotonic()
    fs = find(blob)
    assert time.monotonic() - t0 < 2
    assert [f.kind for f in fs] == ["github_pat"]
