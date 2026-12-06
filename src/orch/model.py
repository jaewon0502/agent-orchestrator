"""P1a data model shared by intake, scheduler, checks, judge and merge queue.

Plain frozen dataclasses and enums, no I/O. The DB layer (orch.store) stores
these; every other P1a module takes and returns them. Field names follow the
card JSON of DESIGN §3.1 so a card file maps onto ``CardSpec`` one to one.

P1a additions to the §3.1 example, needed to run a card at all:
- ``title`` and ``instructions``: what the worker is asked to do. The plan
  writes "input, expected output, edge cases" per card (§3.1); a manual P1a
  card carries that text here.
- ``end_to_end``: marks the one goal-wide acceptance card (§3.2 item 4).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import StrEnum

from orch.types import Outcome


class CardKind(StrEnum):
    BUILD = "build"
    TEST = "test"  # writes acceptance tests for a build card (§3.1)
    PLAN = "plan"  # the only kind allowed to change protected repo files (§9.3)
    CHORE = "chore"  # setup that must already pass on the base SHA (§3.1)


class Size(StrEnum):
    TRIVIAL = "trivial"
    SMALL = "small"
    STANDARD = "standard"
    LARGE = "large"

    @property
    def rank(self) -> int:
        return _SIZE_ORDER.index(self)

    @classmethod
    def max(cls, a: Size, b: Size) -> Size:
        return a if a.rank >= b.rank else b


_SIZE_ORDER = (Size.TRIVIAL, Size.SMALL, Size.STANDARD, Size.LARGE)


class Effect(StrEnum):
    """Side-effect class (§6.1). P1a runs SE0-SE2, refuses SE4 at intake (§6.1)."""

    SE0 = "SE0"
    SE1 = "SE1"
    SE2 = "SE2"
    SE3 = "SE3"
    SE4 = "SE4"

    @property
    def rank(self) -> int:
        return int(self.value[2])


class Runner(StrEnum):
    """Runner class (§7.1)."""

    R0 = "R0"
    R1 = "R1"
    R2 = "R2"
    R3 = "R3"


class RoleName(StrEnum):
    """Routing roles of routes.toml (§4.1). ``command*`` belong to P1b."""

    PLAN = "plan"
    TEST = "test"
    BUILD = "build"
    VERIFY = "verify"
    CHORE = "chore"


#: Card kind -> routing role of the worker that carries it out.
KIND_ROLE: dict[CardKind, RoleName] = {
    CardKind.BUILD: RoleName.BUILD,
    CardKind.TEST: RoleName.TEST,
    CardKind.PLAN: RoleName.PLAN,
    CardKind.CHORE: RoleName.CHORE,
}


class CardState(StrEnum):
    """Lifecycle of one card in the DB. Transitions live in orch.manager."""

    WAITING = "waiting"  # depends_on not merged, or its acceptance ref not pinned yet
    READY = "ready"  # may start an attempt once admission (§17.3) allows
    RUNNING = "running"  # a worker attempt is live
    CHECKING = "checking"  # deterministic checks (§8.1), non-exec first then R2
    RED_CHECK = "red_check"  # test card: tests must collect and fail on the base (§3.2 item 6)
    JUDGING = "judging"  # one verdict (§8.2-8.5)
    PINNED = "pinned"  # test card: refs/orch/acceptance/<card_id> fixed (end-to-end cards wait here)
    QUEUED = "queued"  # waiting in the repo's merge queue (§9.1)
    MERGING = "merging"  # candidate being built, rechecked and CAS-merged
    MERGED = "merged"
    HELD = "held"  # three strikes or a blocked attempt; needs `orch unhold` (§5, §10)
    STOPPED = "stopped"  # partial stop on this card (§11.2)
    CANCELLED = "cancelled"


TERMINAL_CARD_STATES = frozenset({CardState.MERGED, CardState.CANCELLED})


class GoalState(StrEnum):
    NEEDS_CARDS = "needs_cards"  # P1a: a person must submit a card file (§18.1 '지금 할 일')
    ACTIVE = "active"
    DONE = "done"
    CANCELLED = "cancelled"


class VerdictValue(StrEnum):
    PASS = "PASS"
    PASS_CONDITIONAL = "PASS_CONDITIONAL"
    FAIL = "FAIL"
    ERROR = "ERROR"


class Diversity(StrEnum):
    """§8.4. Only ``cross_vendor`` and ``same_vendor_diff_model`` meet decision 3."""

    CROSS_VENDOR = "cross_vendor"
    SAME_VENDOR_DIFF_MODEL = "same_vendor_diff_model"
    SAME_MODEL_FRESH = "same_model_fresh"


class MergeStatus(StrEnum):
    QUEUED = "queued"
    COMMITTING = "committing"  # written before the CAS update-ref (§2.1 two-phase record)
    MERGED = "merged"
    CONFLICT = "conflict"  # merge-tree conflict: rework, not a task failure (§9.1)
    FAILED = "failed"  # recheck on the candidate failed
    REVERTED = "reverted"


# ---------------------------------------------------------------------------
# Card as submitted (§3.1)


@dataclass(frozen=True, kw_only=True)
class Expect:
    tests_min: int = 1
    failed: int = 0
    skipped: int = 0  # skip, xfail and deselect together must not exceed this (§3.1)


@dataclass(frozen=True, kw_only=True)
class DoneCriterion:
    """One machine check. argv is an array, never a shell string (§3.1).

    The card never names a JUnit output path: the manager injects one at run
    time (§3.1 v4). ``runner`` picks the JUnit adapter (pytest, vitest, jest,
    go, cargo).
    """

    runner: str
    argv: tuple[str, ...]
    expect: Expect = field(default_factory=Expect)


@dataclass(frozen=True, kw_only=True)
class Acceptance:
    card: str  # slug in the submitted file, card id once stored
    paths: tuple[str, ...]  # globs, repo-relative
    test_ids: tuple[str, ...]


@dataclass(frozen=True, kw_only=True)
class CardSpec:
    slug: str
    kind: CardKind
    title: str
    instructions: str
    depends_on: tuple[str, ...] = ()  # slugs as submitted, ids once stored
    owns_paths: tuple[str, ...] = ()
    acceptance: Acceptance | None = None  # required for build cards (§3.2 item 3)
    done_criteria: tuple[DoneCriterion, ...] = ()
    size_planned: Size = Size.SMALL
    effect_request: Effect = Effect.SE1
    untrusted_inputs: bool = False
    timeout_min: int = 45
    context_files: tuple[str, ...] = ()
    milestone: str | None = None
    artifact_out_est_gb: float | None = None
    input_refs: tuple[str, ...] = ()
    end_to_end: bool = False  # the goal-wide acceptance card (§3.2 item 4); kind must be test


# ---------------------------------------------------------------------------
# Stored records


@dataclass(frozen=True, kw_only=True)
class Repo:
    id: str  # "R1"
    source_path: str  # the person's own repository (never written by the manager)
    canonical_path: str  # repos/<repo_id>.git, manager-owned bare repo (§2.1)
    default_branch: str = "main"
    remote_url: str | None = None
    public: bool | None = None  # None: not checked yet


@dataclass(frozen=True, kw_only=True)
class Goal:
    id: str  # "G1"
    repo_id: str
    prompt: str  # original text, kept verbatim (§8.2 the judge reads it)
    state: GoalState
    milestone: str | None = None
    #: SE4 pre-approvals. Always empty in P1a: SE4 cards are refused at intake (§6.1).
    allowed_effects: tuple[Effect, ...] = (Effect.SE0, Effect.SE1, Effect.SE2)
    created_at: float = 0.0


@dataclass(frozen=True, kw_only=True)
class Card:
    id: str  # "C00001", issued by the manager (§3.1 v4)
    goal_id: str
    repo_id: str
    lineage_id: str  # "L1", attached by the manager, never by the plan (§3.1)
    spec: CardSpec  # depends_on and acceptance.card already resolved to card ids
    state: CardState
    #: refs/orch/acceptance/<id> commit once a test card is pinned.
    acceptance_ref: str | None = None
    #: sha256 per acceptance file path, recorded when pinned (§3.1).
    acceptance_hashes: tuple[tuple[str, str], ...] = ()
    hold_reason: str | None = None
    created_at: float = 0.0


@dataclass(frozen=True, kw_only=True)
class Offering:
    """(harness, route, model, effort) bundle (§4.2), role independent.

    ``model_alias`` is what routes.toml says ("default", a tier alias);
    ``model`` is what aliases.toml resolves it to and what the CLI gets.
    """

    id: str  # "<harness>.<route>.<model_alias>.<effort>"
    harness: str  # "claude" | "agy"
    route: str  # "claude_plan" | "google_plan" (API routes are P3)
    model_alias: str
    model: str
    effort: str | None
    model_vendor: str  # "anthropic" | "google" (§4.2)
    limit_owner: str  # account + limit bundle, e.g. "anthropic:subscription" (§4.2, §17.6)

    @staticmethod
    def make_id(harness: str, route: str, model_alias: str, effort: str | None) -> str:
        return f"{harness}.{route}.{model_alias}.{effort or 'none'}"


@dataclass(frozen=True, kw_only=True)
class AttemptRecord:
    id: str  # "A1"
    card_id: str
    lineage_id: str
    role: RoleName
    offering_id: str
    host_id: str  # "mac", hosts.toml key
    base_sha: str  # main commit the attempt started from
    start_tree: str  # tree the worker saw: base + acceptance overlay (§3.1)
    started_at: float
    ended_at: float | None = None
    outcome: Outcome | None = None
    reason: str | None = None
    result_tree: str | None = None  # collected work tree (§7.1 R1: never the worker's own .git)
    pgid: int | None = None
    counts_as_failure: bool = False


@dataclass(frozen=True, kw_only=True)
class Finding:
    text: str
    path: str | None = None
    severity: str | None = None


@dataclass(frozen=True, kw_only=True)
class Verdict:
    """Record shape of §8.5."""

    card_id: str
    attempt_id: str
    head_sha: str
    patch_id: str
    diff_sha256: str
    verifier_offering: str
    served_model: str | None
    diversity: Diversity
    rubric_version: str
    verdict: VerdictValue
    findings: tuple[Finding, ...] = ()
    repro_tests: tuple[str, ...] = ()
