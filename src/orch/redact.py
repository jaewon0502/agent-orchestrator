"""Secret detection and redaction (DESIGN §6.4).

Two methods, as §6.4 asks: token patterns, and registered secrets matched
exactly (or by fingerprint). Findings carry a kind, offsets and a truncated
sha256 fingerprint, never the secret itself, so they are safe to log.

agy login tokens are never registered with the manager, so they are caught by
pattern only (§6.4): Google access tokens (``ya29.``), refresh tokens
(``1//0``) and the JSON fields that hold them.
"""

from __future__ import annotations

import hashlib
import re
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from typing import Any

#: Shortest registered secret accepted; shorter values would mask ordinary text.
MIN_SECRET_LEN = 8

#: Kind used for a registered secret that matches no pattern.
REGISTERED = "registered"

#: Mapping keys whose string values are secrets whatever they look like (redact_obj only).
SENSITIVE_KEYS = frozenset(
    {
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "x-goog-api-key",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "refresh_token",
        "id_token",
        "client_secret",
        "password",
        "secret",
    }
)

_REDACTED_RE = re.compile(r"^\[REDACTED:[a-z_]+\]$")


def fingerprint(secret: str) -> str:
    """Short, log-safe id of a secret: ``sha256:`` + first 16 hex digits (64 bits)."""
    return "sha256:" + hashlib.sha256(secret.encode("utf-8")).hexdigest()[:16]


@dataclass(frozen=True)
class Pattern:
    kind: str
    regex: re.Pattern[str]
    #: Capture group that holds the secret (0: the whole match).
    group: int = 0
    #: Lower wins when matches overlap and the merged finding needs one kind.
    rank: int = 0
    #: Generic patterns only flag values that look random (see _looks_random).
    needs_random: bool = False


# Left boundary for prefixed tokens: not inside a longer identifier or token.
_L = r"(?<![A-Za-z0-9_\-])"
_TOKEN = r"[A-Za-z0-9_\-]"
# Characters of an opaque header or field value (RFC 6750 b64token plus "_").
_VALUE = r"[A-Za-z0-9\-._~+/]"

_PEM_HEAD = r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----"
_PEM_END = r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----"
#: Longest PEM block looked for (an RSA-8192 key is about 6.5 KB of text).
PEM_MAX_CHARS = 16_384

PATTERNS: tuple[Pattern, ...] = (
    # Anthropic. oat/ort are OAuth (setup-token) tokens; api/admin are API keys.
    # The split matters for §6.4 step 3: API keys rotate, subscription tokens need manual reissue.
    Pattern("anthropic_oauth_token", re.compile(_L + r"sk-ant-o(?:at|rt)\d{2}-" + _TOKEN + r"{20,}")),
    Pattern("anthropic_api_key", re.compile(_L + r"sk-ant-(?:api|admin)\d{2}-" + _TOKEN + r"{20,}")),
    Pattern("anthropic_key", re.compile(_L + r"sk-ant-" + _TOKEN + r"{20,}"), rank=1),
    # OpenAI.
    Pattern("openai_project_key", re.compile(_L + r"sk-proj-" + _TOKEN + r"{20,}")),
    Pattern("openai_service_account_key", re.compile(_L + r"sk-svcacct-" + _TOKEN + r"{20,}")),
    Pattern("openai_admin_key", re.compile(_L + r"sk-admin-" + _TOKEN + r"{20,}")),
    # Legacy OpenAI keys embed base64("OpenAI") = "T3BlbkFJ".
    Pattern(
        "openai_key", re.compile(_L + r"sk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20}(?![A-Za-z0-9])"), rank=1
    ),
    # Hugging Face user access tokens: hf_ + 34 base62 characters today.
    Pattern("huggingface_token", re.compile(_L + r"hf_[A-Za-z0-9]{30,64}(?![A-Za-z0-9_])")),
    # GitHub: classic (ghp_), OAuth (gho_), user-to-server (ghu_), server (ghs_), refresh (ghr_).
    Pattern("github_token", re.compile(_L + r"gh[pousr]_[A-Za-z0-9]{36,251}(?![A-Za-z0-9_])")),
    Pattern("github_pat", re.compile(_L + r"github_pat_[A-Za-z0-9]{20,}_[A-Za-z0-9]{40,}")),
    # AWS access key id (long-term AKIA, temporary ASIA): 20 characters.
    Pattern("aws_access_key_id", re.compile(r"(?<![A-Za-z0-9])(?:AKIA|ASIA)[A-Z0-9]{16}(?![A-Za-z0-9])")),
    # AWS secret access key in a credentials file, env line or JSON (as checks.static finds it).
    Pattern(
        "aws_secret_access_key",
        re.compile(r"(?i)aws_secret_access_key[\"']?\s*[:=]\s*[\"']?([A-Za-z0-9/+]{40})(?![A-Za-z0-9/+])"),
        group=1,
        rank=1,
    ),
    # PEM private key (any key type): the whole block. Inside JSON text (a dumped stream
    # event) its line breaks are the two characters "\n". Without an END line within
    # PEM_MAX_CHARS, the header and the base64 lines after it.
    Pattern(
        "private_key",
        re.compile(
            _PEM_HEAD
            + rf"(?:[\s\S]{{0,{PEM_MAX_CHARS}}}?"
            + _PEM_END
            + r"|(?:(?:\s|\\[rn])*[A-Za-z0-9+/=:,\- ]{16,})*)"
        ),
    ),
    # Google / Gemini API key: AIza + 35 characters.
    Pattern("google_api_key", re.compile(_L + r"AIza" + _TOKEN + r"{35}(?!" + _TOKEN + ")")),
    # Google OAuth access token. Dots may appear inside, never at the end.
    Pattern(
        "google_access_token",
        re.compile(r"(?<![A-Za-z0-9_\-.])ya29\." + _TOKEN + r"{20,}(?:\." + _TOKEN + r"+)*"),
    ),
    # Google OAuth refresh token.
    # P0-CONFIRM: that agy stores Google refresh tokens in this "1//0..." shape. The token
    # file is never read by tests; confirm the shape on the paid P0 run's agy home.
    Pattern("google_refresh_token", re.compile(r"(?<![A-Za-z0-9_/])1//0" + _TOKEN + r"{30,}")),
    # Authorization header (HTTP or JSON text), any scheme.
    Pattern(
        "authorization_header",
        re.compile(
            r"(?i)(?<![A-Za-z0-9])(?:proxy-)?authorization[\"']?\s*[:=]\s*[\"']?"
            r"(?:(?:bearer|basic|token)\s+)?(" + _VALUE + r"{16,}=*)"
        ),
        group=1,
        rank=2,
        needs_random=True,
    ),
    # "Bearer <token>" on its own, e.g. a header value inside a parsed JSON log.
    Pattern(
        "bearer_token",
        re.compile(r"(?<![A-Za-z0-9])(?i:bearer)\s+(" + _VALUE + r"{20,}=*)"),
        group=1,
        rank=2,
        needs_random=True,
    ),
    # key=value / "key": "value" with a secret-bearing name (env files, JSON, token files).
    Pattern(
        "secret_field",
        re.compile(
            r"(?i)(?<![A-Za-z0-9])(?:x-api-key|x-goog-api-key|api[_-]?key|access[_-]?token|"
            r"refresh[_-]?token|id[_-]?token|client[_-]?secret|password)[\"']?\s*[:=]\s*[\"']?"
            r"(" + _VALUE + r"{16,}=*)"
        ),
        group=1,
        rank=2,
        needs_random=True,
    ),
)

_RANK_REGISTERED = 3
_SEGMENT_SPLIT = re.compile(r"[^A-Za-z0-9]+")
_DIGIT_RUN = re.compile(r"\d+")


def _looks_random(value: str) -> bool:
    """True when ``value`` has a long segment with scattered digits or dense mixed case.

    Keeps generic patterns off identifiers such as ``settings.ANTHROPIC_API_KEY``,
    ``oauth2AccessTokenProvider`` or ``YOUR_ACCESS_TOKEN`` while base62/base64
    tokens still match.
    """
    for seg in _SEGMENT_SPLIT.split(value):
        if len(seg) < 12:
            continue
        if len(_DIGIT_RUN.findall(seg)) >= 2:
            return True
        letters = [c for c in seg if c.isalpha()]
        if len(letters) >= 12:
            upper = sum(c.isupper() for c in letters) / len(letters)
            if 0.3 <= upper <= 0.8:
                return True
    return False


@dataclass(frozen=True)
class Finding:
    """One secret found in a text. Holds no secret material."""

    kind: str
    start: int
    end: int
    #: fingerprint() of the matched text, for reports and registered-key lookup.
    fingerprint: str = field(default="", compare=False)
    #: The match is a registered secret (exact value or known fingerprint).
    registered: bool = False


@dataclass(frozen=True)
class _Hit:
    start: int
    end: int
    rank: int
    kind: str
    registered: bool


class Redactor:
    """Find and mask secrets. Never logs or returns a secret value."""

    def __init__(
        self,
        known_secrets: Iterable[str] = (),
        *,
        known_fingerprints: Iterable[str] = (),
        patterns: Iterable[Pattern] = PATTERNS,
    ) -> None:
        secrets = sorted({s for s in known_secrets if s}, key=len, reverse=True)
        if any(len(s) < MIN_SECRET_LEN for s in secrets):
            # The value itself is never put in the message.
            raise ValueError(f"registered secret shorter than {MIN_SECRET_LEN} characters")
        self._known_re = re.compile("|".join(map(re.escape, secrets))) if secrets else None
        self._known_count = len(secrets)
        self._known_fps = frozenset(known_fingerprints) | {fingerprint(s) for s in secrets}
        self._patterns = tuple(patterns)

    def __repr__(self) -> str:
        return f"Redactor(known_secrets=<{self._known_count}>, patterns={len(self._patterns)})"

    def _hits(self, text: str) -> list[_Hit]:
        hits: list[_Hit] = []
        if self._known_re is not None:
            for m in self._known_re.finditer(text):
                hits.append(_Hit(m.start(), m.end(), _RANK_REGISTERED, REGISTERED, True))
        for p in self._patterns:
            for m in p.regex.finditer(text):
                start, end = m.span(p.group)
                if start == end or (p.needs_random and not _looks_random(m.group(p.group))):
                    continue
                registered = bool(self._known_fps) and fingerprint(text[start:end]) in self._known_fps
                hits.append(_Hit(start, end, p.rank, p.kind, registered))
        return hits

    def find(self, text: str) -> list[Finding]:
        """Non-overlapping findings in text order. Overlapping hits merge into one span."""
        hits = sorted(self._hits(text), key=lambda h: (h.start, -h.end))
        findings: list[Finding] = []
        group: list[_Hit] = []
        end = -1
        for h in [*hits, None]:
            if h is not None and h.start < end:
                group.append(h)
                end = max(end, h.end)
                continue
            if group:
                start = group[0].start
                best = min(group, key=lambda g: g.rank)
                fp = fingerprint(text[start:end])
                registered = any(g.registered for g in group) or fp in self._known_fps
                findings.append(Finding(best.kind, start, end, fp, registered))
            if h is not None:
                group, end = [h], h.end
        return findings

    def redact(self, text: str) -> str:
        """Replace every finding with ``[REDACTED:<kind>]``."""
        out: list[str] = []
        pos = 0
        for f in self.find(text):
            out.append(text[pos : f.start])
            out.append(f"[REDACTED:{f.kind}]")
            pos = f.end
        out.append(text[pos:])
        return "".join(out)

    def redact_obj(self, obj: Any) -> Any:
        """Redacted copy of a JSON-like value (dict, list, tuple, str, scalars).

        String values under a key in SENSITIVE_KEYS are masked even when no
        pattern matches, e.g. ``{"x-api-key": "<opaque>"}`` in a proxy log.
        """
        if isinstance(obj, str):
            return self.redact(obj)
        if isinstance(obj, Mapping):
            return {
                (self.redact(k) if isinstance(k, str) else k): self._redact_value(k, v)
                for k, v in obj.items()
            }
        if isinstance(obj, list):
            return [self.redact_obj(v) for v in obj]
        if isinstance(obj, tuple):
            return tuple(self.redact_obj(v) for v in obj)
        return obj

    def _redact_value(self, key: Any, value: Any) -> Any:
        redacted = self.redact_obj(value)
        if (
            isinstance(key, str)
            and key.lower() in SENSITIVE_KEYS
            and isinstance(value, str)
            and redacted == value
            and len(value) >= MIN_SECRET_LEN
            and not _REDACTED_RE.match(value)
        ):
            return "[REDACTED:sensitive_field]"
        return redacted


#: Pattern-only redactor for callers without registered secrets.
DEFAULT = Redactor()


def find(text: str) -> list[Finding]:
    return DEFAULT.find(text)


def redact(text: str) -> str:
    return DEFAULT.redact(text)


def redact_obj(obj: Any) -> Any:
    return DEFAULT.redact_obj(obj)
