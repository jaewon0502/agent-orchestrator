"""Offering selection, exhaustion records, infra breaker and reset pacing (DESIGN §4.3, §4.4, §5, §8.4).

Pure functions over plain data. Callers pass the role's offerings in routes.toml
order, the offerings' statuses, the limit bundles and an explicit ``now`` (epoch
seconds); randomness comes in as an injected ``random.Random``. State changes come
back as action records and the manager, the only DB writer, persists them.

Nothing here caps how many attempts run at once (§7.4, §14 P1a): selecting the
same offering again is always allowed. Width is decided by admission
(``orch.admission``, §17.3) and provider rate control (§17.6, P1c).

Limit bundles (§4.4, §17.6) are keyed by ``(limit_owner, window)``:

- ``window is None``: the whole bundle of that account is exhausted (no window
  reported, or billing_blocked). Every offering with that ``limit_owner`` waits.
- ``window`` named (e.g. a per-model weekly window, §4.4 v3): only offerings whose
  ``model`` is in ``BundleState.models`` wait. P1a-DEFAULT: the code holds no model
  ids, so it cannot know which models a provider window covers. It records the
  model of each offering that hit the window; a second model hitting the same window
  joins the set, so an account-wide window costs at most one extra non-counting
  attempt per model (quota_exhausted never counts as a task failure, §5).
"""

from __future__ import annotations

import math
import random
import re
from collections.abc import Iterable, Mapping, MutableMapping, Sequence
from dataclasses import dataclass, field

from orch.classify import DEFAULT_EXHAUSTION_S, Classification
from orch.model import Diversity, Offering, RoleName, Size
from orch.types import Outcome

#: Effort steps, lowest first (§4.3 item 4). Efforts outside this ladder (or None)
#: are used as written and never stepped.
EFFORT_LADDER: tuple[str, ...] = ("low", "medium", "high", "xhigh")
#: Sizes that start one effort step below the offering's effort (§4.3 item 4).
LOW_START_SIZES = frozenset({Size.TRIVIAL, Size.SMALL})

#: Infra failures on different cards in a row before the breaker trips (§5 "K번(기본 3)").
INFRA_BREAKER_K = 3
#: P1a-DEFAULT: a tripped (harness_version, route, credential) is retried after this
#: long (§5 "나중에 다시 시험한다" gives no interval).
BREAKER_RETEST_S = 1800.0
#: Outcomes the breaker counts (§5 "인프라 실패": transient / timeout_infra).
INFRA_OUTCOMES = frozenset({Outcome.TRANSIENT, Outcome.TIMEOUT_INFRA})
#: P1a-DEFAULT: outcomes that prove the harness, route and credential worked, so they
#: end a streak. resource_pressure and superseded never count and never reset (§5);
#: account and drift outcomes are handled by exhaustion/disable records instead.
BREAKER_RESET_OUTCOMES = frozenset(
    {Outcome.SUCCEEDED, Outcome.TASK_FAIL, Outcome.VERIFIER_FAIL, Outcome.COMMANDER_CHECK_FAIL}
)

#: Reset pacing (§4.4): at most this share of the waiting set per minute ...
RELEASE_SHARE_PER_MIN = 0.2
#: ... each attempt with a random 0-120 s delay.
RELEASE_JITTER_MAX_S = 120.0
RELEASE_PERIOD_S = 60.0

BundleKey = tuple[str, str | None]
#: (model_vendor, served model, or the resolved requested model when the CLI does not
#: report one) of an attempt, compared for §8.4 diversity (§4.1 v4).
Identity = tuple[str, str]


@dataclass(frozen=True, kw_only=True)
class OfferingStatus:
    """Per-offering state the manager keeps (§4.3 item 1)."""

    offering_id: str
    disabled: bool = False
    disabled_reason: str | None = None  # Korean, shown in `orch top`
    exhausted_until: float | None = None  # epoch seconds


@dataclass(frozen=True, kw_only=True)
class BundleState:
    exhausted_until: float  # epoch seconds
    #: Windowed entries only: models seen hitting this window (module docstring).
    #: Empty on a windowed entry means "whole bundle" (safe side).
    models: frozenset[str] = frozenset()


Bundles = MutableMapping[BundleKey, BundleState]


# ----------------------------------------------------------------- availability


@dataclass(frozen=True)
class Unavailable:
    reason_ko: str
    #: When it frees up by itself; None for disabled offerings (need a person or retest).
    reset_at: float | None


def _minutes(seconds: float) -> int:
    return max(1, math.ceil(seconds / 60.0))


def _bundle_applies(key: BundleKey, state: BundleState, offering: Offering) -> bool:
    owner, window = key
    if owner != offering.limit_owner:
        return False
    if window is None or not state.models:
        return True
    return offering.model in state.models


def why_unavailable(
    offering: Offering,
    status: OfferingStatus | None,
    bundles: Mapping[BundleKey, BundleState],
    now: float,
) -> Unavailable | None:
    """None when the offering may be used now (§4.3 item 1), else why not.

    Available means not disabled and every applicable ``exhausted_until < now``.
    """
    if status is not None and status.disabled:
        return Unavailable(f"{offering.id}: 꺼짐({status.disabled_reason or '이유 없음'})", None)
    until: float | None = None
    label = ""
    if status is not None and status.exhausted_until is not None and status.exhausted_until >= now:
        until, label = status.exhausted_until, "한도 소진"
    for key, state in bundles.items():
        if state.exhausted_until >= now and _bundle_applies(key, state, offering):
            if until is None or state.exhausted_until > until:
                owner, window = key
                until = state.exhausted_until
                label = f"{owner}{' ' + window if window else ''} 한도 소진"
    if until is None:
        return None
    return Unavailable(f"{offering.id}: {label}, {_minutes(until - now)}분 뒤 풀림", until)


def is_available(
    offering: Offering,
    status: OfferingStatus | None,
    bundles: Mapping[BundleKey, BundleState],
    now: float,
) -> bool:
    return why_unavailable(offering, status, bundles, now) is None


# -------------------------------------------------------------------- selection


@dataclass(frozen=True, kw_only=True)
class Selection:
    offering: Offering
    #: Effort to launch with: the offering's own effort, or a ladder step (§4.3 item 4).
    effort: str | None
    #: Position on the escalation ladder that was used (0 = first try).
    step: int = 0
    #: verify only: provisional §8.4 diversity from the requested model. The judge must
    #: recompute it with ``diversity()`` on the served model after the run (§4.1 v4).
    diversity: Diversity | None = None
    #: False only for a verify pick of the same model in a fresh session: that verdict
    #: cannot satisfy decision 3, so the caller waits and alerts (§8.4).
    satisfies_decision3: bool = True
    note_ko: str = ""
    #: Why other offerings were skipped (Korean, for `orch top`).
    skipped_ko: tuple[str, ...] = ()
    #: Earliest time a skipped offering frees up by itself (for the wait in the flagged case).
    earliest_reset: float | None = None


@dataclass(frozen=True, kw_only=True)
class NoSelection:
    """Nothing usable now (§4.4: wait until the earliest reset and alert)."""

    reasons_ko: tuple[str, ...]
    earliest_reset: float | None
    #: The pick waits for its login home (§4.3 item 2): the seat frees itself when that
    #: process ends, so nobody needs to act (DN-20).
    login_wait: bool = False


def _norm(s: str | None) -> str:
    return (s or "").strip().lower()


#: Separators between the parts of a model name ("claude-sonnet-5", "models/gemini-x@001").
_MODEL_SEP_RE = re.compile(r"[-@/:]")


def same_model(a: str, b: str) -> bool:
    """Whether two model names name the same model, erring towards "same".

    P1a-DEFAULT: a served name often carries a date or version suffix the requested
    alias lacks ("x-4-5" vs "x-4-5-20251101"), so one name being the other plus a
    "-suffix" (or "@suffix") also counts as the same model. A CLI alias is also the
    same model as a served id that holds it as whole name parts ("sonnet" and
    "claude-sonnet-5-20260101", §1.7: aliases.toml names Claude models by CLI alias,
    the CLI reports full ids). Erring this way can only downgrade a verdict to
    same_model_fresh (no merge), never fake diversity (§8.4).
    """
    x, y = _norm(a), _norm(b)
    if not x or not y:
        return x == y
    if x == y:
        return True
    short, long_ = (x, y) if len(x) < len(y) else (y, x)
    if long_.startswith(short) and long_[len(short)] in "-@":
        return True
    s_parts = [p for p in _MODEL_SEP_RE.split(short) if p]
    l_parts = [p for p in _MODEL_SEP_RE.split(long_) if p]
    n = len(s_parts)
    return 0 < n < len(l_parts) and any(l_parts[i : i + n] == s_parts for i in range(len(l_parts) - n + 1))


_DIVERSITY_RANK = {
    Diversity.SAME_MODEL_FRESH: 0,
    Diversity.SAME_VENDOR_DIFF_MODEL: 1,
    Diversity.CROSS_VENDOR: 2,
}


def diversity(build_identity: Identity, verifier_identity: Identity) -> Diversity:
    """§8.4 diversity of a verdict, from (model_vendor, served-or-requested model) pairs (§4.1 v4).

    The model is compared first: the same model is same_model_fresh even when the two
    sides name different vendors (DN-04). An empty vendor on either side is never
    cross_vendor (unknown is not different).
    """
    bv, bm = build_identity
    vv, vm = verifier_identity
    # DN-04: the same model is same_model_fresh whatever vendor each side names, so a
    # wrong vendor in aliases.toml cannot make a model judge its own work (decision 3).
    if same_model(bm, vm):
        return Diversity.SAME_MODEL_FRESH
    if _norm(bv) and _norm(vv) and _norm(bv) != _norm(vv):
        return Diversity.CROSS_VENDOR
    return Diversity.SAME_VENDOR_DIFF_MODEL


def least_diversity(build_identities: Iterable[Identity], verifier_identity: Identity) -> Diversity:
    """The most conservative §8.4 diversity over every name the build model may go by.

    The build is known by its recorded served model and by its requested model; when
    the two disagree (a helper model reported first, an alias), the verdict must
    differ from both to count as diverse.
    """
    builds = list(dict.fromkeys(build_identities))
    if not builds:
        raise ValueError("at least one build identity is needed (§8.4)")
    return min((diversity(b, verifier_identity) for b in builds), key=_DIVERSITY_RANK.__getitem__)


def _efforts(offering: Offering, *, start_lower: bool) -> list[str | None]:
    if offering.effort not in EFFORT_LADDER:
        return [offering.effort]
    i = EFFORT_LADDER.index(offering.effort)
    start = max(0, i - 1) if start_lower else i
    return list(EFFORT_LADDER[start:])


def effort_ladder(available: Sequence[Offering], size: Size) -> list[tuple[Offering, str | None]]:
    """Escalation steps for one card, step k used after k counted task failures (§4.3 item 4).

    Order: effort, then model, then vendor ("effort → 모델 → 회사"), shaped so that another
    model sees the card within the three strikes of §5 (owner decision 2026-12-07, DN-23).
    P1a-DEFAULT (the design gives the order, not the steps):
    - step 0: the first offering at its start effort: trivial/small one effort step below
      its effort (never below ``low``), other sizes its own effort;
    - step 1: the same offering one effort step up (at most one step on the first offering);
    - then the first offering of the same vendor with another model (``same_model`` says
      no), at its own effort, then the first offering of another vendor, at its own
      effort; with no other model of the vendor the other vendor comes right after step 1;
    - after those, the rest in the old order: each offering from its start effort up to
      the top of ``EFFORT_LADDER`` (xhigh, not only the effort written in routes.toml),
      same vendor first, vendors in order of first appearance;
    - an offering whose effort is off the ladder (or None) is one step;
    - a (harness, route, model, effort) already on the ladder is not repeated.
    """
    if not available:
        return []
    vendors: list[str] = []
    for o in available:
        if o.model_vendor not in vendors:
            vendors.append(o.model_vendor)
    ordered = [o for v in vendors for o in available if o.model_vendor == v]
    steps: list[tuple[Offering, str | None]] = []
    seen: set[tuple[str, str, str, str | None]] = set()

    def add(o: Offering, effort: str | None) -> None:
        key = (o.harness, o.route, o.model, effort)
        if key not in seen:
            seen.add(key)
            steps.append((o, effort))

    first = ordered[0]
    low_start = size in LOW_START_SIZES
    for effort in _efforts(first, start_lower=low_start)[:2]:
        add(first, effort)
    other_model = next(
        (o for o in ordered if o.model_vendor == first.model_vendor and not same_model(o.model, first.model)),
        None,
    )
    other_vendor = next((o for o in ordered if o.model_vendor != first.model_vendor), None)
    for o in (other_model, other_vendor):
        if o is not None:
            add(o, _efforts(o, start_lower=False)[0])
    for idx, o in enumerate(ordered):
        for effort in _efforts(o, start_lower=idx == 0 and low_start):
            add(o, effort)
    return steps


def select(
    role: RoleName,
    offerings: Sequence[Offering],
    statuses: Mapping[str, OfferingStatus],
    bundles: Mapping[BundleKey, BundleState],
    *,
    now: float,
    exclude_ids: Iterable[str] = (),
    build_identity: Identity | None = None,
    build_aliases: Iterable[Identity] = (),
    size: Size = Size.SMALL,
    prior_failures: int = 0,
    login_busy: Iterable[str] = (),
) -> Selection | NoSelection:
    """Pick the offering for the next attempt of ``role`` (§4.3).

    ``offerings`` is the role's list in routes.toml order (P1a order: list order,
    §4.3 item 3). ``exclude_ids`` drops offerings for this pick only (e.g. the
    verify offering that just gave verifier_error, §5). ``prior_failures`` is the
    number of counted task failures in the lineage so far (§5). ``login_busy``:
    harnesses whose login home at the place is taken (§4.3 item 2,
    ``login_seat_limit``): a pick of one of them waits for its seat (``_seat_wait``).

    verify follows §8.4 before list order (§4.1): a different ``model_vendor`` than
    ``build_identity`` first, then the same vendor with another model; the same model
    in a fresh session comes back only flagged ``satisfies_decision3=False``.
    ``build_aliases``: other names of the build model (its requested model); a verify
    offering must differ from every name (``least_diversity``). The effort ladder does
    not apply to verify (P1a-DEFAULT: §8.3 sets the verify depth by size instead).
    """
    if prior_failures < 0:
        raise ValueError("prior_failures must be >= 0")
    excluded = set(exclude_ids)
    available: list[Offering] = []
    skipped: list[str] = []
    resets: list[float] = []
    for o in offerings:
        if o.id in excluded:
            skipped.append(f"{o.id}: 이번 선택에서 제외")
            continue
        why = why_unavailable(o, statuses.get(o.id), bundles, now)
        if why is not None:
            skipped.append(why.reason_ko)
            if why.reset_at is not None:
                resets.append(why.reset_at)
            continue
        available.append(o)
    earliest = min(resets) if resets else None
    if not available:
        reasons = tuple(skipped) or (f"{role.value} 역할에 쓸 offering이 없음",)
        return NoSelection(reasons_ko=reasons, earliest_reset=earliest)

    if role is RoleName.VERIFY:
        if build_identity is None:
            raise ValueError("verify selection needs the build identity (§8.4)")
        builds = (build_identity, *build_aliases)
        return _seat_wait(_select_verify(available, builds, tuple(skipped), earliest), login_busy)

    steps = effort_ladder(available, size)
    # P1a-DEFAULT: past the end of the ladder the last step is reused; the
    # three-in-a-row hold (§5) normally stops the lineage before that.
    step = min(prior_failures, len(steps) - 1)
    offering, effort = steps[step]
    sel = Selection(
        offering=offering, effort=effort, step=step, skipped_ko=tuple(skipped), earliest_reset=earliest
    )
    return _seat_wait(sel, login_busy)


def _seat_wait(sel: Selection, login_busy: Iterable[str]) -> Selection | NoSelection:
    """DN-20: a taken login home delays the pick, it never reroutes it. The offering the
    router chose (its ladder step, its §8.4 diversity) waits for the seat, which frees
    itself when that CLI's process ends: no person is needed (``login_wait``)."""
    o = sel.offering
    if o.harness not in set(login_busy):
        return sel
    why = f"{o.id}: {LOGIN_BUSY_KO.format(harness=o.harness)}"
    return NoSelection(reasons_ko=(why, *sel.skipped_ko), earliest_reset=sel.earliest_reset, login_wait=True)


#: §4.3 item 2: why an offering was skipped while its login home is taken (DN-20).
LOGIN_BUSY_KO = "{harness} 로그인 홈이 사용 중"
#: Capability-table values of ``auth_concurrency`` (adapters.base.Capability).
AUTH_PER_HOME = "per_home"


def login_seat_limit(auth_mode: str) -> int | None:
    """How many processes of a harness may share one login home (one OS user on one
    place) at a time (§4.3 item 2, DN-20): 1 for a CLI whose login cannot be shared
    (``per_home``; agy until P0 measures it, §6.3, #2098), None (no limit) otherwise.
    P1a-DEFAULT: ``unknown`` is not limited; only a declared ``per_home`` is."""
    return 1 if auth_mode == AUTH_PER_HOME else None


def lacks_cross_verifier(worker: Offering, verifiers: Iterable[Offering]) -> bool:
    """No offering in ``verifiers`` is another model than ``worker`` (§8.4, decision 3):
    a verdict on that worker's output could never be a merging PASS (DN-24)."""
    return all(same_model(worker.model, v.model) for v in verifiers)


def _select_verify(
    available: Sequence[Offering],
    builds: Sequence[Identity],
    skipped: tuple[str, ...],
    earliest: float | None,
) -> Selection:
    by_rank: dict[Diversity, Offering] = {}
    for o in available:
        d = least_diversity(builds, (o.model_vendor, o.model))
        by_rank.setdefault(d, o)
    for d in (Diversity.CROSS_VENDOR, Diversity.SAME_VENDOR_DIFF_MODEL):
        if d in by_rank:
            o = by_rank[d]
            return Selection(
                offering=o, effort=o.effort, diversity=d, skipped_ko=skipped, earliest_reset=earliest
            )
    o = by_rank[Diversity.SAME_MODEL_FRESH]
    return Selection(
        offering=o,
        effort=o.effort,
        diversity=Diversity.SAME_MODEL_FRESH,
        satisfies_decision3=False,
        note_ko="다른 모델 판정자가 없음: 같은 모델 판정은 병합 조건을 채우지 못해 대기하고 알림",
        skipped_ko=skipped,
        earliest_reset=earliest,
    )


# ------------------------------------------------------- exhaustion and disables


@dataclass(frozen=True, kw_only=True)
class SetExhausted:
    limit_owner: str
    window: str | None
    until: float
    models: frozenset[str] = frozenset()


@dataclass(frozen=True, kw_only=True)
class DisableOffering:
    offering_id: str
    reason_ko: str


@dataclass(frozen=True, kw_only=True)
class DisableHarnessVersion:
    harness: str
    harness_version: str | None
    reason_ko: str


RouterAction = SetExhausted | DisableOffering | DisableHarnessVersion

_DISABLE_KO = {
    Outcome.AUTH_INVALID: "인증 오류(auth_invalid)",
    Outcome.MODEL_UNAVAILABLE: "모델을 쓸 수 없음(model_unavailable)",
    Outcome.HARNESS_DRIFT: "CLI 버전 이상(harness_drift)",
}


def disable_reason_ko(outcome: Outcome) -> str | None:
    """The ``offerings.disabled_reason`` that ``apply_classification`` gives ``outcome``
    (None: the outcome turns nothing off). The manager reads it to turn back on what a
    rolled-back CLI version turned off (owner decision 3)."""
    return _DISABLE_KO.get(outcome)


def apply_classification(
    bundles: Bundles,
    offering: Offering,
    classification: Classification,
    now: float,
    *,
    all_offerings: Iterable[Offering] = (),
    harness_version: str | None = None,
) -> list[RouterAction]:
    """Turn one attempt's classification into router state changes (§4.4, §5).

    - quota_exhausted / billing_blocked: ``exhausted_until`` on the limit bundle,
      only on the named window when classify reported one (§4.4 v3). No usable
      reset time: now + 1 hour. ``bundles`` is updated in place and the same change
      is returned as ``SetExhausted``. Idempotent: an existing, still running entry
      keeps the later of the two times.
    - auth_invalid / model_unavailable: disable that offering (§5).
    - harness_drift: disable that harness version and every offering of the harness
      in ``all_offerings`` (§5 "해당 CLI 버전 차단").
    - Everything else (transient refusals included, §4.4) changes nothing here.
    The caller persists the returned actions.
    """
    outcome = classification.outcome
    if outcome in (Outcome.QUOTA_EXHAUSTED, Outcome.BILLING_BLOCKED):
        quota = outcome is Outcome.QUOTA_EXHAUSTED
        until = classification.exhausted_until if quota else None
        if until is None or until <= now:
            until = now + DEFAULT_EXHAUSTION_S
        window = classification.limit_window if quota else None
        key: BundleKey = (offering.limit_owner, window)
        old = bundles.get(key)
        if old is not None and old.exhausted_until < now:
            old = None  # an expired entry starts over
        models: frozenset[str] = frozenset()
        if window is not None:
            models = frozenset({offering.model}) | (old.models if old else frozenset())
        new_until = until if old is None else max(old.exhausted_until, until)
        bundles[key] = BundleState(exhausted_until=new_until, models=models)
        return [SetExhausted(limit_owner=offering.limit_owner, window=window, until=new_until, models=models)]
    if outcome in (Outcome.AUTH_INVALID, Outcome.MODEL_UNAVAILABLE):
        return [DisableOffering(offering_id=offering.id, reason_ko=_DISABLE_KO[outcome])]
    if outcome is Outcome.HARNESS_DRIFT:
        reason = _DISABLE_KO[outcome]
        ids = [offering.id]
        for o in all_offerings:
            if o.harness == offering.harness and o.id not in ids:
                ids.append(o.id)
        actions: list[RouterAction] = [
            DisableHarnessVersion(harness=offering.harness, harness_version=harness_version, reason_ko=reason)
        ]
        actions.extend(DisableOffering(offering_id=i, reason_ko=reason) for i in ids)
        return actions
    return []


# ---------------------------------------------------------------- infra breaker

#: (harness_version, route, credential) (§5 인프라 차단기).
BreakerKey = tuple[str, str, str]


@dataclass
class _BreakerState:
    cards: list[str] = field(default_factory=list)
    tripped_at: float | None = None


class InfraBreaker:
    """§5 인프라 차단기: K infra failures in a row on different cards switch the
    (harness_version, route, credential) off; it is retried later.

    - Only transient and timeout_infra count. A repeat on a card already in the
      streak neither adds nor resets ("서로 다른 작업에서").
    - resource_pressure and superseded never count (§5); outcomes in
      ``BREAKER_RESET_OUTCOMES`` end the streak and close a tripped breaker.
    - After ``retest_after_s`` the breaker lets attempts through again; one more
      infra failure trips it at once, a success clears it.
    """

    def __init__(self, *, k: int = INFRA_BREAKER_K, retest_after_s: float = BREAKER_RETEST_S) -> None:
        if k < 1:
            raise ValueError("k must be >= 1")
        self.k = k
        self.retest_after_s = retest_after_s
        self._state: dict[BreakerKey, _BreakerState] = {}

    def record(self, key: BreakerKey, card_id: str, outcome: Outcome, now: float) -> bool:
        """Record one finished attempt. True when this record tripped (or re-tripped) the breaker."""
        if outcome in INFRA_OUTCOMES:
            st = self._state.setdefault(key, _BreakerState())
            if st.tripped_at is not None:
                st.tripped_at = now  # failed again after the retest interval: stay off
                return True
            if card_id not in st.cards:
                st.cards.append(card_id)
            if len(st.cards) >= self.k:
                st.tripped_at = now
                return True
            return False
        if outcome in BREAKER_RESET_OUTCOMES:
            self._state.pop(key, None)
        return False

    def is_tripped(self, key: BreakerKey) -> bool:
        st = self._state.get(key)
        return st is not None and st.tripped_at is not None

    def is_open(self, key: BreakerKey, now: float) -> bool:
        """True while attempts on ``key`` must not start (tripped, retest time not reached)."""
        st = self._state.get(key)
        return st is not None and st.tripped_at is not None and now < st.tripped_at + self.retest_after_s

    def streak(self, key: BreakerKey) -> int:
        st = self._state.get(key)
        return 0 if st is None else len(st.cards)

    def clear(self, key: BreakerKey) -> None:
        self._state.pop(key, None)


# ---------------------------------------------------------------- reset pacing


def release_plan(
    waiting_attempt_ids: Iterable[str], reset_at: float, rng: random.Random
) -> list[tuple[str, float]]:
    """When each waiting attempt may start after a limit reset (§4.4).

    At most ``RELEASE_SHARE_PER_MIN`` of the waiting set in any 60 s span, and every
    attempt at least a random 0-120 s after its slot. Attempts keep their order
    roughly (slot = position // per-minute share), jitter mixes neighbours.
    P1a-DEFAULT: at least one attempt per minute, so fewer than five waiting
    attempts still drain (one a minute).

    Returns (attempt_id, release_time) sorted by release time. Guarantees: every
    time >= reset_at; any half-open 60 s window holds at most ``per_min`` releases;
    the j-th release is at most reset_at + 120 + 60 * (j // per_min).
    """
    ids = list(dict.fromkeys(waiting_attempt_ids))
    if not ids:
        return []
    per_min = max(1, math.floor(RELEASE_SHARE_PER_MIN * len(ids)))
    cands = sorted(
        (reset_at + RELEASE_PERIOD_S * (i // per_min) + rng.uniform(0.0, RELEASE_JITTER_MAX_S), i)
        for i in range(len(ids))
    )
    times: list[float] = []
    for j, (cand, _) in enumerate(cands):
        t = cand if j < per_min else max(cand, times[j - per_min] + RELEASE_PERIOD_S)
        times.append(t)
    return [(ids[i], t) for (_, i), t in zip(cands, times, strict=True)]


class ReleasePacer:
    """§4.4 reset pacing for work that waited on an exhausted limit.

    ``wait(item, reset_at)`` notes that ``item`` could not start because a limit is
    exhausted until ``reset_at`` (None: it waits for something else). Once a noted
    reset time has passed, every item that waited for it gets its slot from
    ``release_plan`` in one go, and ``may_start`` is False until that slot. Items that
    never waited on a reset always may start. ``started`` drops an item; ``retain``
    drops every item not in the given set (cards that left the waiting state).
    State lives in memory only: after a manager restart the waiting set is rebuilt
    from the next selections.
    """

    def __init__(self, rng: random.Random | None = None) -> None:
        self._rng = rng if rng is not None else random.Random()
        self._waiting: dict[str, float] = {}
        self._release: dict[str, float] = {}

    def wait(self, item: str, reset_at: float | None) -> None:
        self._release.pop(item, None)
        if reset_at is None:
            self._waiting.pop(item, None)
        else:
            self._waiting[item] = reset_at

    def may_start(self, item: str, now: float) -> bool:
        due: dict[float, list[str]] = {}
        for i, reset_at in self._waiting.items():
            if reset_at <= now:
                due.setdefault(reset_at, []).append(i)
        for reset_at, ids in due.items():
            for i, t in release_plan(ids, reset_at, self._rng):
                self._release[i] = t
                del self._waiting[i]
        t = self._release.get(item)
        return t is None or t <= now

    def release_at(self, item: str) -> float | None:
        return self._release.get(item)

    def started(self, item: str) -> None:
        self._waiting.pop(item, None)
        self._release.pop(item, None)

    def retain(self, items: Iterable[str]) -> None:
        keep = set(items)
        for d in (self._waiting, self._release):
            for i in [i for i in d if i not in keep]:
                del d[i]
