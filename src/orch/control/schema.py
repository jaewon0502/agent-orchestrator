"""Control file schemas and strict loaders (DESIGN §4.1, §4.2, §19.2).

The person edits four TOML files and rubric markdown under
``~/.config/agent-orchestrator/control/``; they take effect only through
`orch policy apply` (§19.3), which validates here first. Validation is strict:
unknown keys, wrong types and out-of-range values are errors, every error
names the file and key, and all errors are reported at once. Messages are
Korean because the person reads them.

Global rule (§14 P1a "설정 파일에 고정 동시 개수 키가 없다"): no key anywhere
may fix a concurrency count. Concurrency comes from measurement and
admission (§17.3), never from config.

Code has no model ids (§4.1): routes.toml names aliases, aliases.toml maps
them to the CLI's model name.
"""

from __future__ import annotations

import hashlib
import re
import tomllib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from orch import redact
from orch.adapters.agy import EFFORTS as AGY_EFFORTS
from orch.adapters.claude import EFFORT_LEVELS as CLAUDE_EFFORTS
from orch.model import Offering, RoleName
from orch.router import lacks_cross_verifier, same_model

POLICY = "policy.toml"
ROUTES = "routes.toml"
HOSTS = "hosts.toml"
ALIASES = "aliases.toml"
TOML_FILES = (POLICY, ROUTES, HOSTS, ALIASES)
RUBRIC_DIR = "rubrics"
DEFAULT_RUBRIC = "default"


class ControlError(Exception):
    """One or more control file problems. ``errors`` are Korean, one per problem."""

    def __init__(self, errors: Sequence[str]) -> None:
        self.errors: tuple[str, ...] = tuple(dict.fromkeys(errors))
        super().__init__("\n".join(self.errors))


# ---------------------------------------------------------------------------
# Concurrency-count keys (§14 P1a, §4.3 step 2 "고정된 동시 개수는 없다")

BANNED_CONCURRENCY_KEYS = frozenset(
    {
        "max_workers",
        "concurrency",
        "parallel",
        "parallelism",
        "max_concurrent",
        "workers",
        "slots",
        "max_parallel",
    }
)
#: Name parts that make any key a concurrency count, e.g. "worker_slots", "maxConcurrent".
_BANNED_PARTS = frozenset({"concurrency", "concurrent", "parallel", "parallelism", "workers", "slots"})
_CAMEL = re.compile(r"([a-z0-9])([A-Z])")


def is_concurrency_key(name: str) -> bool:
    if name.lower() in BANNED_CONCURRENCY_KEYS:
        return True
    parts = re.split(r"[^a-z0-9]+", _CAMEL.sub(r"\1_\2", name).lower())
    return any(p in _BANNED_PARTS for p in parts)


def _ban_walk(file: str, obj: Any, path: str, errors: list[str]) -> None:
    if isinstance(obj, dict):
        for key, value in obj.items():
            p = f"{path}.{key}" if path else str(key)
            if is_concurrency_key(str(key)):
                errors.append(
                    f"{file} {p}: 동시 실행 개수를 고정하는 키는 쓸 수 없습니다. 개수는 측정으로 정합니다"
                )
            _ban_walk(file, value, p, errors)
    elif isinstance(obj, list):
        for i, value in enumerate(obj):
            _ban_walk(file, value, f"{path}[{i}]", errors)


# ---------------------------------------------------------------------------
# Small typed readers


_TYPE_NAMES: dict[type, str] = {
    bool: "참/거짓(true/false)",
    int: "정수",
    float: "숫자",
    str: "문자열",
    list: "목록",
    dict: "표",
}


def _is_type(value: Any, typ: type) -> bool:
    if typ is bool:
        return isinstance(value, bool)
    if typ is int:
        return isinstance(value, int) and not isinstance(value, bool)
    if typ is float:
        return isinstance(value, int | float) and not isinstance(value, bool)
    return isinstance(value, typ)


def _unknown_keys(
    file: str, path: str, table: Mapping[str, Any], allowed: Sequence[str], errors: list[str]
) -> None:
    for key in table:
        if key in allowed or is_concurrency_key(key):  # banned keys get their own message
            continue
        p = f"{path}.{key}" if path else key
        errors.append(f"{file} {p}: 모르는 키입니다. 쓸 수 있는 키: {', '.join(allowed)}")


def _typed(file: str, path: str, value: Any, typ: type, errors: list[str]) -> bool:
    if _is_type(value, typ):
        return True
    errors.append(f"{file} {path}: {_TYPE_NAMES[typ]} 값이어야 합니다")
    return False


Check = Callable[[Any], str | None]


def _one_of(*allowed: str) -> Check:
    def check(v: Any) -> str | None:
        return (
            None
            if v in allowed
            else " 또는 ".join(f'"{a}"' for a in allowed) + f" 중 하나여야 합니다 (지금 {v!r})"
        )

    return check


def _between(lo: float, hi: float) -> Check:
    return lambda v: None if lo <= v <= hi else f"{lo:g}~{hi:g} 사이여야 합니다 (지금 {v!r})"


def _at_least(lo: float, *, strict: bool = False) -> Check:
    if strict:
        return lambda v: None if v > lo else f"{lo:g}보다 커야 합니다 (지금 {v!r})"
    return lambda v: None if v >= lo else f"{lo:g} 이상이어야 합니다 (지금 {v!r})"


def _thresholds(v: Any) -> str | None:
    if not all(_is_type(x, float) and x > 0 for x in v):
        return "0보다 큰 숫자 목록이어야 합니다"
    if any(b <= a for a, b in zip(v, v[1:], strict=False)):
        return "작은 값부터 커지는 순서여야 합니다"
    return None


def _keychain_ref(v: Any) -> str | None:
    if "://" in v:
        return "URL이 아니라 키체인 항목 이름을 적으세요"
    return None


# ---------------------------------------------------------------------------
# policy.toml (§19.2). Defaults are the §19.2 values.


@dataclass(frozen=True, kw_only=True)
class MemoryPolicy:
    mode: str = "max"


@dataclass(frozen=True, kw_only=True)
class QuotaPolicy:
    aimd_enabled: bool = True
    reserve_at_90pct: bool = True
    human_reserve_pct: int = 0


@dataclass(frozen=True, kw_only=True)
class CreditsPolicy:
    allow_claude_overage_fallback: bool = True
    allow_google_ai_credits: bool = False


#: P1a-DEFAULT: one agy login home (owner decision 2026-12-07, §6.3, §17.6).
AGY_LOGIN_HOMES_DEFAULT = 1
AGY_LOGIN_HOMES_MAX = 8


@dataclass(frozen=True, kw_only=True)
class AgyPolicy:
    #: How many orch-owned agy login homes (``agy-homes/1..n``) workers and judges use;
    #: one agy process per home at a time (per_home). Each needs one login.
    login_homes: int = AGY_LOGIN_HOMES_DEFAULT


@dataclass(frozen=True, kw_only=True)
class MergeQueuePolicy:
    backpressure_enabled: bool = True
    backpressure_threshold_min: int = 60


@dataclass(frozen=True, kw_only=True)
class PlacementPolicy:
    transfer_time_to_gib_per_min: float = 0.25
    mac_large_artifact_wait_max_min: int = 30


@dataclass(frozen=True, kw_only=True)
class CommanderPolicy:
    soft_guard_mode: str = "warn"


@dataclass(frozen=True, kw_only=True)
class AlertsPolicy:
    cost_usd_thresholds: tuple[float, ...] = (20.0, 50.0, 100.0)
    webhook_url_keychain_ref: str = ""
    notify_on_goal_complete: bool = True


@dataclass(frozen=True, kw_only=True)
class RemoteControlPolicy:
    enabled: bool = False


@dataclass(frozen=True, kw_only=True)
class UiPolicy:
    intent_enabled: bool = True


@dataclass(frozen=True, kw_only=True)
class Policy:
    memory: MemoryPolicy = field(default_factory=MemoryPolicy)
    quota: QuotaPolicy = field(default_factory=QuotaPolicy)
    credits: CreditsPolicy = field(default_factory=CreditsPolicy)
    agy: AgyPolicy = field(default_factory=AgyPolicy)
    merge_queue: MergeQueuePolicy = field(default_factory=MergeQueuePolicy)
    placement: PlacementPolicy = field(default_factory=PlacementPolicy)
    commander: CommanderPolicy = field(default_factory=CommanderPolicy)
    alerts: AlertsPolicy = field(default_factory=AlertsPolicy)
    remote_control: RemoteControlPolicy = field(default_factory=RemoteControlPolicy)
    ui: UiPolicy = field(default_factory=UiPolicy)


#: section -> (dataclass, {key: (type, extra check)}).
_POLICY_SPEC: dict[str, tuple[type, dict[str, tuple[type, Check | None]]]] = {
    "memory": (MemoryPolicy, {"mode": (str, _one_of("max", "normal"))}),
    "quota": (
        QuotaPolicy,
        {
            "aimd_enabled": (bool, None),
            "reserve_at_90pct": (bool, None),
            "human_reserve_pct": (int, _between(0, 50)),
        },
    ),
    "credits": (
        CreditsPolicy,
        {"allow_claude_overage_fallback": (bool, None), "allow_google_ai_credits": (bool, None)},
    ),
    "agy": (AgyPolicy, {"login_homes": (int, _between(1, AGY_LOGIN_HOMES_MAX))}),
    "merge_queue": (
        MergeQueuePolicy,
        {"backpressure_enabled": (bool, None), "backpressure_threshold_min": (int, _at_least(1))},
    ),
    "placement": (
        PlacementPolicy,
        {
            "transfer_time_to_gib_per_min": (float, _at_least(0, strict=True)),
            "mac_large_artifact_wait_max_min": (int, _at_least(0)),
        },
    ),
    "commander": (CommanderPolicy, {"soft_guard_mode": (str, _one_of("warn", "reject"))}),
    "alerts": (
        AlertsPolicy,
        {
            "cost_usd_thresholds": (list, _thresholds),
            "webhook_url_keychain_ref": (str, _keychain_ref),
            "notify_on_goal_complete": (bool, None),
        },
    ),
    "remote_control": (RemoteControlPolicy, {"enabled": (bool, None)}),
    "ui": (UiPolicy, {"intent_enabled": (bool, None)}),
}


def parse_policy(doc: Mapping[str, Any], errors: list[str]) -> Policy:
    """Missing sections and keys take the §19.2 defaults (P1a-DEFAULT)."""
    _unknown_keys(POLICY, "", doc, list(_POLICY_SPEC), errors)
    sections: dict[str, Any] = {}
    for name, (cls, keys) in _POLICY_SPEC.items():
        if name not in doc:
            continue
        table = doc[name]
        if not _typed(POLICY, f"[{name}]", table, dict, errors):
            continue
        _unknown_keys(POLICY, name, table, list(keys), errors)
        values: dict[str, Any] = {}
        for key, (typ, check) in keys.items():
            if key not in table:
                continue
            path = f"{name}.{key}"
            v = table[key]
            if not _typed(POLICY, path, v, typ, errors):
                continue
            problem = check(v) if check else None
            if problem:
                errors.append(f"{POLICY} {path}: {problem}")
                continue
            if typ is float:
                v = float(v)
            if typ is list:
                v = tuple(float(x) for x in v)
            values[key] = v
        sections[name] = cls(**values)
    return Policy(**sections)


# ---------------------------------------------------------------------------
# aliases.toml (P1a plan): [harness.<harness>.<alias>] model, vendor

HARNESSES = ("claude", "agy")
#: Harnesses that exist in the design but are off by the person's decision (§4.1).
OFF_HARNESSES = {"codex": "꺼 둠: 사용자 결정, 키 등록 뒤 켬"}
VENDORS = ("anthropic", "google")
#: The Claude CLI serves Anthropic models only; agy can also call Claude models (§4.2).
#: P1a-DEFAULT: agy aliases may therefore name either vendor.
HARNESS_VENDORS = {"claude": ("anthropic",), "agy": ("google", "anthropic")}
EFFORTS: dict[str, frozenset[str]] = {"claude": frozenset(CLAUDE_EFFORTS), "agy": frozenset(AGY_EFFORTS)}
_EFFORT_ORDER = ("low", "medium", "high", "xhigh", "max")
_NAME_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")


def _effort_rank(effort: str) -> tuple[int, str]:
    return (_EFFORT_ORDER.index(effort) if effort in _EFFORT_ORDER else len(_EFFORT_ORDER), effort)


_MODEL_HINT = {
    "claude": "claude CLI가 받는 모델 이름이나 별칭(예: opus)을 적으세요",
    "agy": "agy가 보여 주는 Gemini 모델 이름을 적으세요",
}


@dataclass(frozen=True, kw_only=True)
class Alias:
    model: str  # what the CLI gets; "" until the person fills it in
    vendor: str  # model_vendor (§4.2)


def _harness_name(file: str, path: str, name: str, errors: list[str]) -> bool:
    if name in OFF_HARNESSES:
        errors.append(f'{file} {path}: "{name}" 하네스는 {OFF_HARNESSES[name]}')
        return False
    if name not in HARNESSES:
        errors.append(f"{file} {path}: 하네스는 {' 또는 '.join(HARNESSES)}만 쓸 수 있습니다 (지금 {name!r})")
        return False
    return True


def parse_aliases(doc: Mapping[str, Any], errors: list[str]) -> dict[str, dict[str, Alias]]:
    _unknown_keys(ALIASES, "", doc, ["harness"], errors)
    out: dict[str, dict[str, Alias]] = {}
    root = doc.get("harness", {})
    if not _typed(ALIASES, "[harness]", root, dict, errors):
        return out
    for harness, table in root.items():
        hpath = f"harness.{harness}"
        if is_concurrency_key(harness) or not _harness_name(ALIASES, hpath, harness, errors):
            continue
        if not _typed(ALIASES, f"[{hpath}]", table, dict, errors):
            continue
        out[harness] = {}
        for alias, entry in table.items():
            apath = f"{hpath}.{alias}"
            if is_concurrency_key(alias):
                continue
            if not _NAME_RE.match(alias):
                errors.append(f"{ALIASES} {apath}: 별칭 이름은 영문, 숫자, _, -만 씁니다")
                continue
            if not _typed(ALIASES, f"[{apath}]", entry, dict, errors):
                continue
            _unknown_keys(ALIASES, apath, entry, ["model", "vendor"], errors)
            ok = True
            for key in ("model", "vendor"):
                if key not in entry:
                    errors.append(f"{ALIASES} {apath}.{key}: 빠졌습니다")
                    ok = False
                elif not _typed(ALIASES, f"{apath}.{key}", entry[key], str, errors):
                    ok = False
            if not ok:
                continue
            model, vendor = entry["model"].strip(), entry["vendor"]
            if vendor not in HARNESS_VENDORS[harness]:
                errors.append(
                    f"{ALIASES} {apath}.vendor: {harness} 하네스에는 "
                    + " 또는 ".join(f'"{v}"' for v in HARNESS_VENDORS[harness])
                    + f"만 씁니다 (지금 {vendor!r})"
                )
                continue
            if model and (model.startswith("-") or any(c.isspace() or not c.isprintable() for c in model)):
                errors.append(f"{ALIASES} {apath}.model: 공백이나 '-'로 시작하는 이름은 쓸 수 없습니다")
                continue
            out[harness][alias] = Alias(model=model, vendor=vendor)
    return out


# ---------------------------------------------------------------------------
# routes.toml (§4.1): [roles.<role>] offerings = [{harness, route, model, effort}]

#: Route -> (harness, limit_owner). P1a has the two subscription routes only.
ROUTE_TABLE: dict[str, tuple[str, str]] = {
    "claude_plan": ("claude", "anthropic:subscription"),
    "google_plan": ("agy", "google:subscription"),
}
#: Pay-per-use API routes of the design; refused until P3 (§4.5, §14 P3).
API_ROUTES = frozenset({"anthropic_api", "gemini_api", "openai_api"})
#: Commander roles (§16.8, §16.10): accepted and validated, unused in P1a.
COMMANDER_ROLES = ("command", "command_lead", "command_idle")
ROLE_NAMES = tuple(r.value for r in RoleName)


@dataclass(frozen=True, kw_only=True)
class RouteEntry:
    """One ``offerings`` item of routes.toml before alias resolution."""

    role: str
    index: int
    harness: str
    route: str
    model_alias: str
    effort: str | None

    @property
    def where(self) -> str:
        return f"roles.{self.role}.offerings[{self.index}]"


def parse_routes(doc: Mapping[str, Any], errors: list[str]) -> dict[str, list[RouteEntry]]:
    """Entries per role, in order. Every P1a role must list at least one offering
    (P1a-DEFAULT: a missing role would only fail later, at the first card of that kind)."""
    _unknown_keys(ROUTES, "", doc, ["roles"], errors)
    roles = doc.get("roles", {})
    out: dict[str, list[RouteEntry]] = {}
    if not _typed(ROUTES, "[roles]", roles, dict, errors):
        return out
    allowed_roles = [*ROLE_NAMES, *COMMANDER_ROLES]
    _unknown_keys(ROUTES, "roles", roles, allowed_roles, errors)
    for role in allowed_roles:
        if role not in roles:
            if role in ROLE_NAMES:
                errors.append(f"{ROUTES} roles.{role}: 빠졌습니다. 이 역할의 offering을 하나 이상 적으세요")
            continue
        rpath = f"roles.{role}"
        table = roles[role]
        if not _typed(ROUTES, f"[{rpath}]", table, dict, errors):
            continue
        _unknown_keys(ROUTES, rpath, table, ["offerings"], errors)
        items = table.get("offerings")
        if items is None:
            errors.append(f"{ROUTES} {rpath}.offerings: 빠졌습니다")
            continue
        if not _typed(ROUTES, f"{rpath}.offerings", items, list, errors):
            continue
        if not items:
            errors.append(f"{ROUTES} {rpath}.offerings: 비어 있습니다. offering을 하나 이상 적으세요")
            continue
        entries: list[RouteEntry] = []
        seen: set[str] = set()
        for i, item in enumerate(items):
            entry = _route_entry(role, i, item, errors)
            if entry is None:
                continue
            oid = Offering.make_id(entry.harness, entry.route, entry.model_alias, entry.effort)
            if oid in seen:
                errors.append(f"{ROUTES} {entry.where}: 같은 offering이 이 역할에 두 번 있습니다 ({oid})")
                continue
            seen.add(oid)
            entries.append(entry)
        out[role] = entries
    return out


def _route_entry(role: str, i: int, item: Any, errors: list[str]) -> RouteEntry | None:
    path = f"roles.{role}.offerings[{i}]"
    if not _typed(ROUTES, path, item, dict, errors):
        return None
    _unknown_keys(ROUTES, path, item, ["harness", "route", "model", "effort"], errors)
    for key in ("harness", "route", "model"):
        if key not in item:
            errors.append(f"{ROUTES} {path}.{key}: 빠졌습니다")
            return None
    for key in ("harness", "route", "model", "effort"):
        if key in item and not _typed(ROUTES, f"{path}.{key}", item[key], str, errors):
            return None
    harness, route, alias = item["harness"], item["route"], item["model"]
    effort = item.get("effort")
    if not _harness_name(ROUTES, f"{path}.harness", harness, errors):
        return None
    if route in API_ROUTES:
        errors.append(
            f'{ROUTES} {path}.route: "{route}"는 API 경로라 P3부터 씁니다. 지금은 '
            + ", ".join(ROUTE_TABLE)
            + "만 씁니다"
        )
        return None
    if route not in ROUTE_TABLE:
        errors.append(
            f"{ROUTES} {path}.route: 모르는 경로입니다 ({route!r}). 쓸 수 있는 값: {', '.join(ROUTE_TABLE)}"
        )
        return None
    if ROUTE_TABLE[route][0] != harness:
        errors.append(f'{ROUTES} {path}.route: "{route}"는 {ROUTE_TABLE[route][0]} 하네스로만 씁니다')
        return None
    if not _NAME_RE.match(alias):
        errors.append(f"{ROUTES} {path}.model: 별칭 이름은 영문, 숫자, _, -만 씁니다 (지금 {alias!r})")
        return None
    if effort is not None and effort not in EFFORTS[harness]:
        levels = ", ".join(sorted(EFFORTS[harness], key=_effort_rank))
        errors.append(f"{ROUTES} {path}.effort: {harness}에는 {levels} 중 하나를 씁니다 (지금 {effort!r})")
        return None
    return RouteEntry(role=role, index=i, harness=harness, route=route, model_alias=alias, effort=effort)


def resolve_offerings(
    entries: Mapping[str, Sequence[RouteEntry]], aliases: Mapping[str, Mapping[str, Alias]]
) -> dict[str, tuple[Offering, ...]]:
    """Turn route entries into offerings through the alias table (§4.1, §4.2).

    Raises ControlError naming each alias to add or fill in, with the places
    that use it, one message per alias.
    """
    missing: dict[tuple[str, str], list[str]] = {}
    empty: dict[tuple[str, str], list[str]] = {}
    out: dict[str, tuple[Offering, ...]] = {}
    for role, items in entries.items():
        resolved: list[Offering] = []
        for e in items:
            alias = aliases.get(e.harness, {}).get(e.model_alias)
            key = (e.harness, e.model_alias)
            if alias is None:
                missing.setdefault(key, []).append(e.where)
                continue
            if not alias.model:
                empty.setdefault(key, []).append(e.where)
                continue
            resolved.append(
                Offering(
                    id=Offering.make_id(e.harness, e.route, e.model_alias, e.effort),
                    harness=e.harness,
                    route=e.route,
                    model_alias=e.model_alias,
                    model=alias.model,
                    effort=e.effort,
                    model_vendor=alias.vendor,
                    limit_owner=ROUTE_TABLE[e.route][1],
                )
            )
        out[role] = tuple(resolved)
    errors = [
        f"{ALIASES} [harness.{h}.{a}]: 없습니다. model과 vendor를 적어 추가하세요 "
        f"(쓰는 곳: {ROUTES} {', '.join(w)})"
        for (h, a), w in missing.items()
    ] + [
        f"{ALIASES} harness.{h}.{a}.model: 비어 있습니다. {_MODEL_HINT[h]} (쓰는 곳: {ROUTES} {', '.join(w)})"
        for (h, a), w in empty.items()
    ]
    if errors:
        raise ControlError(errors)
    return out


# ---------------------------------------------------------------------------
# hosts.toml (§19.2, §17.1)

HOST_KINDS = ("mac", "docker_local", "ssh_vm", "docker_remote")
DOCKER_KINDS = frozenset({"docker_local", "docker_remote"})
REMOTE_KINDS = frozenset({"ssh_vm", "docker_remote"})
_COMMON_KEYS = ("kind", "enabled", "memory_gib_hint")
_REMOTE_KEYS = ("ssh_target", "provider", "usd_per_hour", "spot", "managed", "parent", "agy_worker_users")
#: P1a-DEFAULT: keys allowed per kind; e.g. ssh_target on a mac host is an error.
HOST_KEYS: dict[str, tuple[str, ...]] = {
    "mac": _COMMON_KEYS,
    "docker_local": (*_COMMON_KEYS, "r2_image"),
    "ssh_vm": (*_COMMON_KEYS, *_REMOTE_KEYS),
    "docker_remote": (*_COMMON_KEYS, "r2_image", *_REMOTE_KEYS),
}
_HOST_TYPES: dict[str, type] = {
    "kind": str,
    "enabled": bool,
    "memory_gib_hint": float,
    "r2_image": str,
    "ssh_target": str,
    "provider": str,
    "usd_per_hour": float,
    "spot": bool,
    "managed": bool,
    "parent": str,
    "agy_worker_users": list,
}
# An ssh destination or ssh config alias. Never starts with "-" (no option injection).
# It must also pass the R2 runner's own check (orch.runners.remote._TARGET: no "%",
# no leading "[", at most 254 characters), or policy apply would accept a host whose
# R2 backend can never be built.
_SSH_TARGET_RE = re.compile(r"^(?:[A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9_\[][A-Za-z0-9._:\[\]-]*$")
_SSH_TARGET_RUNNER_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.@:\[\]-]{0,253}$")
# A docker image reference: name[:tag][@digest]. Never starts with "-".
_IMAGE_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._/:@-]*$")
_UNIX_USER_RE = re.compile(r"^[a-z_][a-z0-9_-]{0,31}$")


@dataclass(frozen=True, kw_only=True)
class HostConfig:
    id: str
    kind: str
    #: P1a-DEFAULT: mac is on unless turned off; every other kind is off unless
    #: ``enabled = true`` (§19.2 "명시적으로 true로 켜야만 사용").
    enabled: bool
    memory_gib_hint: float | None = None
    r2_image: str | None = None  # docker kinds: image the person built with their test toolchain
    ssh_target: str | None = None  # remote kinds
    provider: str | None = None
    usd_per_hour: float | None = None
    spot: bool = False
    managed: bool = False  # only then may the manager create/start/stop the VM (P1c+)
    parent: str | None = None
    agy_worker_users: tuple[str, ...] = ()


def parse_hosts(doc: Mapping[str, Any], errors: list[str]) -> dict[str, HostConfig]:
    _unknown_keys(HOSTS, "", doc, ["hosts"], errors)
    out: dict[str, HostConfig] = {}
    root = doc.get("hosts", {})
    if not _typed(HOSTS, "[hosts]", root, dict, errors):
        return out
    for host_id, table in root.items():
        path = f"hosts.{host_id}"
        if is_concurrency_key(host_id):
            continue
        if not _NAME_RE.match(host_id):
            errors.append(f"{HOSTS} {path}: 장소 이름은 영문, 숫자, _, -만 씁니다")
            continue
        if not _typed(HOSTS, f"[{path}]", table, dict, errors):
            continue
        host = _host(host_id, path, table, errors)
        if host is not None:
            out[host_id] = host
    for h in out.values():
        if h.parent is not None and (h.parent == h.id or h.parent not in out):
            errors.append(
                f"{HOSTS} hosts.{h.id}.parent: 같은 파일의 다른 장소 이름이어야 합니다 (지금 {h.parent!r})"
            )
    # P1a-DEFAULT: at most one "mac" host (the manager's own machine).
    macs = [h.id for h in out.values() if h.kind == "mac"]
    if len(macs) > 1:
        errors.append(f'{HOSTS}: kind = "mac" 장소는 하나만 둡니다 (지금 {", ".join(macs)})')
    return out


def _host(host_id: str, path: str, table: Mapping[str, Any], errors: list[str]) -> HostConfig | None:
    kind = table.get("kind")
    if kind is None:
        errors.append(f"{HOSTS} {path}.kind: 빠졌습니다. {', '.join(HOST_KINDS)} 중 하나를 적으세요")
        return None
    if not _typed(HOSTS, f"{path}.kind", kind, str, errors):
        return None
    if kind not in HOST_KINDS:
        errors.append(f"{HOSTS} {path}.kind: {', '.join(HOST_KINDS)} 중 하나여야 합니다 (지금 {kind!r})")
        return None
    n_errors = len(errors)
    allowed = HOST_KEYS[kind]
    _unknown_keys(HOSTS, path, table, allowed, errors)
    values: dict[str, Any] = {}
    for key in allowed:
        if key == "kind" or key not in table:
            continue
        v = table[key]
        if not _typed(HOSTS, f"{path}.{key}", v, _HOST_TYPES[key], errors):
            continue
        values[key] = float(v) if _HOST_TYPES[key] is float else v

    def bad(key: str, msg: str) -> None:
        errors.append(f"{HOSTS} {path}.{key}: {msg}")

    if "memory_gib_hint" in values and values["memory_gib_hint"] <= 0:
        bad("memory_gib_hint", "0보다 커야 합니다")
    if "usd_per_hour" in values and values["usd_per_hour"] < 0:
        bad("usd_per_hour", "0 이상이어야 합니다")
    if kind in DOCKER_KINDS:
        image = values.get("r2_image")
        if not image:
            bad("r2_image", "빠졌습니다. 테스트 도구를 넣어 만든 R2 이미지 이름을 적으세요")
        elif not _IMAGE_RE.match(image):
            bad("r2_image", f"이미지 이름 꼴이 아닙니다 (지금 {image!r})")
    if kind in REMOTE_KINDS:
        target = values.get("ssh_target")
        if not target:
            bad("ssh_target", "빠졌습니다. user@host 꼴로 적으세요")
        elif not (_SSH_TARGET_RE.match(target) and _SSH_TARGET_RUNNER_RE.match(target)):
            bad(
                "ssh_target",
                "user@host 꼴(254자까지)이어야 하고 '-'나 '['로 시작하거나 '%'를 쓸 수 없습니다 "
                f"(지금 {target!r})",
            )
        users = values.get("agy_worker_users", [])
        if not all(isinstance(u, str) and _UNIX_USER_RE.match(u) for u in users):
            bad("agy_worker_users", "유닉스 사용자 이름 목록이어야 합니다")
        elif len(set(users)) != len(users):
            bad("agy_worker_users", "같은 이름이 두 번 있습니다")
    if len(errors) > n_errors:
        return None
    parent = values.get("parent") or None
    return HostConfig(
        id=host_id,
        kind=kind,
        enabled=values.get("enabled", kind == "mac"),
        memory_gib_hint=values.get("memory_gib_hint"),
        r2_image=values.get("r2_image"),
        ssh_target=values.get("ssh_target"),
        provider=values.get("provider") or None,
        usd_per_hour=values.get("usd_per_hour"),
        spot=values.get("spot", False),
        managed=values.get("managed", False),
        parent=parent,
        agy_worker_users=tuple(values.get("agy_worker_users", ())),
    )


# ---------------------------------------------------------------------------
# The whole control directory


@dataclass(frozen=True, kw_only=True)
class ControlConfig:
    policy: Policy
    routes: Mapping[RoleName, tuple[Offering, ...]]
    #: command, command_lead, command_idle when present. Validated, unused in P1a.
    commander_routes: Mapping[str, tuple[Offering, ...]]
    hosts: Mapping[str, HostConfig]
    aliases: Mapping[str, Mapping[str, Alias]]
    rubrics: Mapping[str, str]  # name without ".md" -> text

    def offerings(self) -> list[Offering]:
        """Every distinct offering, in routes.toml order (for store.repo.upsert_offerings)."""
        seen: dict[str, Offering] = {}
        for items in [*self.routes.values(), *self.commander_routes.values()]:
            for o in items:
                seen.setdefault(o.id, o)
        return list(seen.values())

    def rubric_version(self, name: str = DEFAULT_RUBRIC) -> str:
        """``<name>@<sha256 prefix>`` of the rubric text, for Verdict.rubric_version (§8.5)."""
        digest = hashlib.sha256(self.rubrics[name].encode("utf-8")).hexdigest()[:12]
        return f"{name}@{digest}"


#: Worker roles whose output a verify offering must be able to judge with another model
#: (§8.4 decision 3, DN-24).
JUDGED_ROLES = (RoleName.BUILD, RoleName.TEST, RoleName.CHORE)


def apply_problems(config: ControlConfig) -> list[str]:
    """Problems `orch policy diff|apply` and setup step 4 refuse on top of the schema (Korean).

    Not part of ``parse_control``: an applied snapshot from before these checks still loads.
    - DN-04: two aliases naming the same model (``router.same_model``) with different
      vendors. No model-name prefix table (§4.1); an agy alias that names another Claude
      model and calls it "google" is a label error the code accepts.
    - DN-24: a build, test or chore offering with no verify offering of another model
      (aliases resolved): no verdict on its output could merge (decision 3), which the
      manager would otherwise learn only after a paid attempt and its R2 checks.
    """
    errors: list[str] = []
    named = [(f"harness.{h}.{n}", a) for h, per in config.aliases.items() for n, a in per.items() if a.model]
    for i, (where_a, a) in enumerate(named):
        for where_b, b in named[i + 1 :]:
            if a.vendor != b.vendor and same_model(a.model, b.model):
                errors.append(
                    f"{ALIASES} {where_a} / {where_b}: 같은 모델({a.model} / {b.model})인데 vendor가 "
                    f"다릅니다({a.vendor} / {b.vendor}). 모델을 만든 회사 하나로 맞추세요(§8.4)"
                )
    verifiers = config.routes.get(RoleName.VERIFY, ())
    for role in JUDGED_ROLES:
        for o in config.routes.get(role, ()):
            if lacks_cross_verifier(o, verifiers):
                errors.append(
                    f"{ROUTES} roles.{role.value}: {o.id}({o.model})와 모델이 다른 verify offering이 "
                    "없습니다. 같은 모델의 판정은 병합 조건(다른 모델의 PASS, 결정 3)을 채우지 못하니 "
                    "roles.verify에 다른 모델을 더하세요"
                )
    return errors


def rubric_file(name: str) -> str:
    return f"{RUBRIC_DIR}/{name}.md"


def _secret_scan(name: str, text: str, errors: list[str]) -> None:
    """Secrets never live in control files (§19.1); snapshots copy them into the DB.

    P1a-DEFAULT: a pattern hit (orch.redact) refuses the bundle."""
    for f in redact.find(text):
        line = text.count("\n", 0, f.start) + 1
        errors.append(
            f"{name} {line}번째 줄: 비밀값처럼 보이는 값({f.kind})이 있습니다. 비밀값은 키체인에 넣으세요"
        )


def parse_control(files: Mapping[str, str]) -> ControlConfig:
    """Validate a bundle (name -> text, as read by orch.control.snapshot) and build
    the config. Raises ControlError with every problem found."""
    errors: list[str] = []
    docs: dict[str, dict[str, Any]] = {}
    for name in TOML_FILES:
        if name not in files:
            errors.append(f"{name}: 파일이 없습니다. `orch init`으로 기본 파일을 만들 수 있습니다")
            continue
        try:
            docs[name] = tomllib.loads(files[name])
        except tomllib.TOMLDecodeError as e:
            errors.append(f"{name}: TOML 문법 오류: {e}")
            continue
        _ban_walk(name, docs[name], "", errors)
    for name, text in files.items():
        _secret_scan(name, text, errors)

    # A missing or unparsable file gets one message above, not follow-up noise below.
    policy = parse_policy(docs[POLICY], errors) if POLICY in docs else Policy()
    entries = parse_routes(docs[ROUTES], errors) if ROUTES in docs else {}
    hosts = parse_hosts(docs[HOSTS], errors) if HOSTS in docs else {}
    aliases = parse_aliases(docs[ALIASES], errors) if ALIASES in docs else {}
    resolved: dict[str, tuple[Offering, ...]] = {}
    if ALIASES in docs:
        try:
            resolved = resolve_offerings(entries, aliases)
        except ControlError as e:
            errors += e.errors

    rubrics: dict[str, str] = {}
    prefix = RUBRIC_DIR + "/"
    for name, text in files.items():
        if name.startswith(prefix) and name.endswith(".md"):
            stem = name[len(prefix) : -3]
            if not _NAME_RE.match(stem):
                errors.append(f"{name}: 루브릭 파일 이름은 영문, 숫자, _, -만 씁니다")
                continue
            rubrics[stem] = text
    # P1a-DEFAULT: rubrics/default.md is required; the judge falls back to it.
    if DEFAULT_RUBRIC not in rubrics:
        errors.append(f"{rubric_file(DEFAULT_RUBRIC)}: 파일이 없습니다. 판정 기본 루브릭이 필요합니다")

    if errors:
        raise ControlError(errors)
    return ControlConfig(
        policy=policy,
        routes={RoleName(r): resolved.get(r, ()) for r in ROLE_NAMES},
        commander_routes={r: resolved[r] for r in COMMANDER_ROLES if r in resolved},
        hosts=hosts,
        aliases=aliases,
        rubrics=rubrics,
    )


def load_control(control_dir: Path) -> ControlConfig:
    """Read and validate a control directory (file checks of orch.control.snapshot)."""
    from orch.control.snapshot import read_bundle  # snapshot imports this module

    bundle = read_bundle(Path(control_dir))
    if bundle.errors:
        raise ControlError(bundle.errors)
    return parse_control(bundle.files)
