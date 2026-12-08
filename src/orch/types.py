"""Shared types for P0: normalized CLI events and attempt outcomes.

Every adapter turns its CLI's own output into the events below, so the rest of
the manager never reads a vendor format directly (DESIGN §1.6, §7.2, §16.8).
Outcomes follow the table in DESIGN §5.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import StrEnum
from typing import Any


class Outcome(StrEnum):
    """How one attempt ended (DESIGN §5). Exactly one per attempt."""

    #: The CLI finished its turn with no failure signal. Whether the task itself
    #: passed is decided later by deterministic checks and the verdict.
    SUCCEEDED = "succeeded"
    TASK_FAIL = "task_fail"
    VERIFIER_FAIL = "verifier_fail"
    VERIFIER_ERROR = "verifier_error"
    QUOTA_EXHAUSTED = "quota_exhausted"
    BILLING_BLOCKED = "billing_blocked"
    AUTH_INVALID = "auth_invalid"
    MODEL_UNAVAILABLE = "model_unavailable"
    HARNESS_DRIFT = "harness_drift"
    TRANSIENT = "transient"
    TIMEOUT_INFRA = "timeout_infra"
    SUPERSEDED = "superseded"
    COMMANDER_CHECK_FAIL = "commander_check_fail"
    RESOURCE_PRESSURE = "resource_pressure"
    RESOURCE_LEAK = "resource_leak"
    POLICY_BLOCK = "policy_block"


#: Outcomes that always count toward the three-in-a-row rule (DESIGN §5).
#: resource_leak counts only in some cases, so the caller decides it.
COUNTS_AS_TASK_FAILURE = frozenset({Outcome.TASK_FAIL, Outcome.VERIFIER_FAIL})


class RateStatus(StrEnum):
    ALLOWED = "allowed"
    WARNING = "allowed_warning"
    REJECTED = "rejected"
    UNKNOWN = "unknown"


class ErrorKind(StrEnum):
    """Vendor-neutral error kinds. classify.py maps them to an Outcome."""

    RATE_LIMIT = "rate_limit"  # 429. Transient or exhaustion: decided with other signals (§4.4)
    OVERLOADED = "overloaded"  # 529
    QUOTA = "quota"  # explicit usage limit reached
    BILLING = "billing"  # billing_error
    CREDITS_REQUIRED = "credits_required"  # plan usage used up, credits needed to continue
    AUTH = "auth"
    MODEL_NOT_FOUND = "model_not_found"
    SERVER = "server"  # 5xx other than 529
    NETWORK = "network"
    INVALID_REQUEST = "invalid_request"
    CONTENT_BLOCKED = "content_blocked"
    TIMEOUT = "timeout"  # the CLI's own time limit (agy --print-timeout)
    #: The CLI itself refused or misapplied our launch: a rejected or unknown flag,
    #: settings not in effect, a startup failure such as sandbox_required_unavailable.
    #: classify.py maps it to harness_drift (§5 "플래그 거부, 설정 불일치").
    HARNESS = "harness"
    #: The CLI says this version may no longer be used and asks for an update (a vendor
    #: forced upgrade). classify.py maps it to transient with ``cli_upgrade`` set; the
    #: manager then follows a newer CLI on PATH or asks the person to update (§4.7).
    UPGRADE_REQUIRED = "upgrade_required"
    UNKNOWN = "unknown"


@dataclass(frozen=True, kw_only=True)
class McpServer:
    name: str
    status: str | None = None  # as reported, e.g. "connected", "failed"


@dataclass(frozen=True, kw_only=True)
class Usage:
    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    #: Reasoning tokens when the CLI reports them separately (agy ``thinking_tokens``).
    #: Claude does not, so it stays 0 there. P0-CONFIRM: whether agy's output_tokens
    #: already include them.
    thinking_tokens: int = 0


@dataclass(frozen=True, kw_only=True)
class Event:
    """Base of every normalized event. ``raw`` keeps the vendor object."""

    harness: str
    raw: Any = field(default=None, repr=False, compare=False)


@dataclass(frozen=True, kw_only=True)
class Init(Event):
    session_id: str | None = None
    cli_version: str | None = None
    #: Model the CLI says it will use. Not proof of the serving model (§1.7).
    model: str | None = None
    permission_mode: str | None = None
    tools: tuple[str, ...] = ()
    mcp_servers: tuple[McpServer, ...] = ()
    #: Claude ``apiKeySource``. None when the CLI does not report it (agy).
    auth_source: str | None = None
    cwd: str | None = None
    slash_commands: tuple[str, ...] = ()
    #: Sandbox state as the CLI reports it in init, normalized to lower case, e.g.
    #: "enabled", "available", "unavailable", "disabled". None: not reported (Claude).
    sandbox: str | None = None


@dataclass(frozen=True, kw_only=True)
class Text(Event):
    text: str


@dataclass(frozen=True, kw_only=True)
class ToolUse(Event):
    id: str | None = None
    name: str
    input: Any = None


@dataclass(frozen=True, kw_only=True)
class ToolResult(Event):
    tool_use_id: str | None = None
    is_error: bool = False


@dataclass(frozen=True, kw_only=True)
class RateLimit(Event):
    status: RateStatus
    #: Provider window name as given, e.g. "five_hour", "seven_day", "seven_day_opus".
    window: str | None = None
    resets_at: float | None = None  # epoch seconds
    utilization: float | None = None  # 0.0 to 1.0
    overage_enabled: bool | None = None
    using_overage: bool | None = None


@dataclass(frozen=True, kw_only=True)
class ApiRetry(Event):
    """The CLI retried by itself. Never a reason to slow down (§4.4, §17.6)."""

    attempt: int | None = None
    max_retries: int | None = None
    delay_ms: int | None = None
    http_status: int | None = None
    error_kind: ErrorKind = ErrorKind.UNKNOWN


@dataclass(frozen=True, kw_only=True)
class Result(Event):
    is_error: bool
    #: Claude result subtype, or agy finished reason.
    subtype: str | None = None
    num_turns: int | None = None
    usage: Usage | None = None
    #: Only models the CLI reports as having served the turn (Claude modelUsage).
    #: Empty means "requested model, serving model not confirmed" (§4.6).
    served_models: tuple[str, ...] = ()
    cost_usd: float | None = None
    #: Claude permission_denials or agy denied_actions. Non-empty means the
    #: run did not complete even when the exit code is 0 (§1.9, §7.2).
    denials: tuple[Any, ...] = ()
    text: str | None = None
    structured: Any = None  # --json-schema output when present


@dataclass(frozen=True, kw_only=True)
class Compaction(Event):
    """The CLI compacted its context. A commander replacement trigger (§16.9)."""

    trigger: str | None = None  # "auto" | "manual" as reported
    pre_tokens: int | None = None


@dataclass(frozen=True, kw_only=True)
class Error(Event):
    kind: ErrorKind
    source: str  # "stream" | "stderr" | "exit"
    http_status: int | None = None
    message: str = ""


@dataclass(frozen=True, kw_only=True)
class Unknown(Event):
    """A line or object the adapter does not understand. Kept, never dropped."""


@dataclass(frozen=True, kw_only=True)
class Problem:
    """A reason to refuse a launch or to stop a run as harness_drift."""

    code: str
    detail: str = ""
