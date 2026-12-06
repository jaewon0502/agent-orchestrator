"""Router: selection order, exhaustion, verify diversity, effort ladder, breaker, reset pacing.

DESIGN §4.3, §4.4, §5, §8.4. Pure functions with an injected clock and RNG.
"""

import random

import pytest

from orch.classify import DEFAULT_EXHAUSTION_S, Classification, RunFacts, classify
from orch.model import Diversity, Offering, RoleName, Size
from orch.router import (
    BundleState,
    DisableHarnessVersion,
    DisableOffering,
    InfraBreaker,
    NoSelection,
    OfferingStatus,
    Selection,
    SetExhausted,
    apply_classification,
    diversity,
    effort_ladder,
    is_available,
    lacks_cross_verifier,
    login_seat_limit,
    release_plan,
    same_model,
    select,
)
from orch.types import Error, ErrorKind, Outcome

NOW = 1_000_000.0
A_OWNER = "anthropic:subscription"
G_OWNER = "google:subscription"


def off(harness: str, route: str, alias: str, model: str, effort: str | None, vendor: str, owner: str):
    return Offering(
        id=Offering.make_id(harness, route, alias, effort),
        harness=harness,
        route=route,
        model_alias=alias,
        model=model,
        effort=effort,
        model_vendor=vendor,
        limit_owner=owner,
    )


CLAUDE = off("claude", "claude_plan", "default", "vendor-a-model-1", "high", "anthropic", A_OWNER)
CLAUDE_ALT = off("claude", "claude_plan", "alt_tier", "vendor-a-model-2", "high", "anthropic", A_OWNER)
AGY = off("agy", "google_plan", "default", "vendor-g-model-1", "high", "google", G_OWNER)


def cls(outcome: Outcome, *, until: float | None = None, window: str | None = None, slow_down=False):
    return Classification(
        outcome=outcome,
        reason="test",
        counts_as_failure=False,
        exhausted_until=until,
        limit_window=window,
        slow_down=slow_down,
    )


def pick(role=RoleName.BUILD, offerings=(CLAUDE, AGY), statuses=None, bundles=None, **kw):
    return select(role, list(offerings), statuses or {}, bundles or {}, now=kw.pop("now", NOW), **kw)


# ------------------------------------------------------------------- list order


def test_list_order_picks_first_available():
    s = pick(size=Size.STANDARD)
    assert isinstance(s, Selection)
    assert s.offering is CLAUDE and s.effort == "high" and s.step == 0
    assert s.diversity is None and s.satisfies_decision3


def test_same_offering_again_and_again_no_cap():
    # §14 P1a: no fixed concurrency; the router keeps no count per offering.
    picks = {pick(size=Size.STANDARD).offering.id for _ in range(50)}
    assert picks == {CLAUDE.id}


def test_disabled_offering_skipped_with_korean_reason():
    st = {CLAUDE.id: OfferingStatus(offering_id=CLAUDE.id, disabled=True, disabled_reason="인증 오류")}
    s = pick(statuses=st, size=Size.STANDARD)
    assert s.offering is AGY
    assert any("꺼짐" in r and "인증 오류" in r for r in s.skipped_ko)


def test_offering_status_exhausted_until():
    st = {CLAUDE.id: OfferingStatus(offering_id=CLAUDE.id, exhausted_until=NOW + 300)}
    assert not is_available(CLAUDE, st[CLAUDE.id], {}, NOW)
    assert is_available(CLAUDE, st[CLAUDE.id], {}, NOW + 301)


def test_whole_bundle_exhausted_skips_every_offering_of_the_owner():
    bundles = {(A_OWNER, None): BundleState(exhausted_until=NOW + 600)}
    s = pick(offerings=(CLAUDE, CLAUDE_ALT, AGY), bundles=bundles, size=Size.STANDARD)
    assert s.offering is AGY
    assert len(s.skipped_ko) == 2 and all("한도 소진" in r and "10분" in r for r in s.skipped_ko)
    assert s.earliest_reset == NOW + 600


def test_windowed_exhaustion_blocks_only_models_that_hit_it():
    bundles = {
        (A_OWNER, "weekly_model_1"): BundleState(exhausted_until=NOW + 600, models=frozenset({CLAUDE.model}))
    }
    s = pick(offerings=(CLAUDE, CLAUDE_ALT, AGY), bundles=bundles, size=Size.STANDARD)
    assert s.offering is CLAUDE_ALT


def test_windowed_entry_without_models_blocks_whole_owner():
    bundles = {(A_OWNER, "five_hour"): BundleState(exhausted_until=NOW + 60)}
    assert not is_available(CLAUDE_ALT, None, bundles, NOW)


def test_exhausted_until_boundary_is_still_exhausted():
    # §4.3 item 1: usable only when exhausted_until < now.
    bundles = {(A_OWNER, None): BundleState(exhausted_until=NOW)}
    assert not is_available(CLAUDE, None, bundles, NOW)
    assert is_available(CLAUDE, None, bundles, NOW + 0.001)


def test_no_selection_carries_reasons_and_earliest_reset():
    bundles = {
        (A_OWNER, None): BundleState(exhausted_until=NOW + 1200),
        (G_OWNER, None): BundleState(exhausted_until=NOW + 300),
    }
    st = {CLAUDE_ALT.id: OfferingStatus(offering_id=CLAUDE_ALT.id, disabled=True)}
    r = pick(offerings=(CLAUDE, CLAUDE_ALT, AGY), statuses=st, bundles=bundles)
    assert isinstance(r, NoSelection)
    assert r.earliest_reset == NOW + 300
    assert len(r.reasons_ko) == 3
    assert any("꺼짐" in x for x in r.reasons_ko)
    assert any("20분 뒤 풀림" in x for x in r.reasons_ko)


def test_no_selection_when_all_disabled_has_no_reset():
    st = {o.id: OfferingStatus(offering_id=o.id, disabled=True) for o in (CLAUDE, AGY)}
    r = pick(statuses=st)
    assert isinstance(r, NoSelection) and r.earliest_reset is None


def test_empty_role_list():
    r = pick(offerings=())
    assert isinstance(r, NoSelection) and r.reasons_ko


# ------------------------------------------------------------- exhaustion records


def test_quota_sets_whole_bundle_and_falls_back_to_next_offering():
    # §14 P1a: a forced exhaustion on the first offering completes on the second.
    bundles: dict = {}
    acts = apply_classification(bundles, CLAUDE, cls(Outcome.QUOTA_EXHAUSTED, until=NOW + 900), NOW)
    assert acts == [SetExhausted(limit_owner=A_OWNER, window=None, until=NOW + 900)]
    assert bundles[(A_OWNER, None)].exhausted_until == NOW + 900
    s = pick(offerings=(CLAUDE, CLAUDE_ALT, AGY), bundles=bundles, size=Size.STANDARD)
    assert s.offering is AGY


def test_quota_from_classify_without_reset_time_defaults_to_one_hour():
    # classify() already puts now + 1 h; the router keeps it.
    err = Error(harness="claude", kind=ErrorKind.QUOTA, source="stream", message="limit")
    c = classify([err], RunFacts(harness="claude", exit_code=1), now=NOW)
    assert c.outcome is Outcome.QUOTA_EXHAUSTED
    bundles: dict = {}
    apply_classification(bundles, CLAUDE, c, NOW)
    assert bundles[(A_OWNER, None)].exhausted_until == NOW + DEFAULT_EXHAUSTION_S


def test_quota_without_until_or_past_until_uses_default():
    for until in (None, NOW - 5):
        bundles: dict = {}
        apply_classification(bundles, CLAUDE, cls(Outcome.QUOTA_EXHAUSTED, until=until), NOW)
        assert bundles[(A_OWNER, None)].exhausted_until == NOW + DEFAULT_EXHAUSTION_S


def test_apply_is_idempotent_and_keeps_the_later_time():
    bundles: dict = {}
    c = cls(Outcome.QUOTA_EXHAUSTED, until=NOW + 900)
    a1 = apply_classification(bundles, CLAUDE, c, NOW)
    snap = dict(bundles)
    a2 = apply_classification(bundles, CLAUDE, c, NOW)
    assert a1 == a2 and bundles == snap
    apply_classification(bundles, CLAUDE, cls(Outcome.QUOTA_EXHAUSTED, until=NOW + 100), NOW)
    assert bundles[(A_OWNER, None)].exhausted_until == NOW + 900


def test_expired_entry_starts_over():
    bundles = {(A_OWNER, "w"): BundleState(exhausted_until=NOW - 10, models=frozenset({"old"}))}
    apply_classification(bundles, CLAUDE, cls(Outcome.QUOTA_EXHAUSTED, until=NOW + 50, window="w"), NOW)
    assert bundles[(A_OWNER, "w")] == BundleState(exhausted_until=NOW + 50, models=frozenset({CLAUDE.model}))


def test_named_window_records_models_and_grows_with_a_second_model():
    bundles: dict = {}
    c = cls(Outcome.QUOTA_EXHAUSTED, until=NOW + 900, window="weekly")
    apply_classification(bundles, CLAUDE, c, NOW)
    assert bundles[(A_OWNER, "weekly")].models == frozenset({CLAUDE.model})
    assert is_available(CLAUDE_ALT, None, bundles, NOW)
    apply_classification(bundles, CLAUDE_ALT, c, NOW)
    assert bundles[(A_OWNER, "weekly")].models == frozenset({CLAUDE.model, CLAUDE_ALT.model})
    assert not is_available(CLAUDE_ALT, None, bundles, NOW)


def test_billing_blocked_sets_whole_bundle_for_one_hour():
    bundles: dict = {}
    apply_classification(bundles, AGY, cls(Outcome.BILLING_BLOCKED, window="ignored"), NOW)
    assert bundles == {(G_OWNER, None): BundleState(exhausted_until=NOW + DEFAULT_EXHAUSTION_S)}


@pytest.mark.parametrize("outcome", [Outcome.TRANSIENT, Outcome.TIMEOUT_INFRA, Outcome.POLICY_BLOCK])
def test_transient_refusals_never_set_exhaustion(outcome):
    bundles: dict = {}
    assert apply_classification(bundles, CLAUDE, cls(outcome, slow_down=True), NOW) == []
    assert bundles == {}


@pytest.mark.parametrize("outcome", [Outcome.AUTH_INVALID, Outcome.MODEL_UNAVAILABLE])
def test_auth_and_model_disable_that_offering(outcome):
    acts = apply_classification({}, CLAUDE, cls(outcome), NOW, all_offerings=(CLAUDE, CLAUDE_ALT, AGY))
    assert len(acts) == 1 and isinstance(acts[0], DisableOffering)
    assert acts[0].offering_id == CLAUDE.id and acts[0].reason_ko


def test_harness_drift_disables_every_offering_of_the_harness():
    acts = apply_classification(
        {},
        CLAUDE,
        cls(Outcome.HARNESS_DRIFT),
        NOW,
        all_offerings=(CLAUDE, AGY, CLAUDE_ALT),
        harness_version="9.9",
    )
    assert acts[0] == DisableHarnessVersion(
        harness="claude", harness_version="9.9", reason_ko=acts[0].reason_ko
    )
    assert [a.offering_id for a in acts[1:]] == [CLAUDE.id, CLAUDE_ALT.id]


# ------------------------------------------------------------------------ verify


def test_verify_prefers_other_vendor_over_list_order():
    s = pick(RoleName.VERIFY, (CLAUDE_ALT, CLAUDE, AGY), build_identity=("anthropic", CLAUDE.model))
    assert s.offering is AGY and s.diversity is Diversity.CROSS_VENDOR and s.satisfies_decision3


def test_verify_after_agy_build_looks_at_claude_first():
    # §4.1 example: agy built, so verify starts from the Claude side.
    s = pick(RoleName.VERIFY, (AGY, CLAUDE_ALT), build_identity=("google", AGY.model))
    assert s.offering is CLAUDE_ALT and s.diversity is Diversity.CROSS_VENDOR


def test_verify_same_vendor_other_model_when_no_other_vendor():
    bundles = {(G_OWNER, None): BundleState(exhausted_until=NOW + 600)}
    s = pick(
        RoleName.VERIFY,
        (CLAUDE, AGY, CLAUDE_ALT),
        bundles=bundles,
        build_identity=("anthropic", CLAUDE.model),
    )
    assert s.offering is CLAUDE_ALT
    assert s.diversity is Diversity.SAME_VENDOR_DIFF_MODEL and s.satisfies_decision3


def test_verify_same_model_only_is_flagged_not_satisfying_decision3():
    bundles = {(G_OWNER, None): BundleState(exhausted_until=NOW + 600)}
    st = {CLAUDE_ALT.id: OfferingStatus(offering_id=CLAUDE_ALT.id, disabled=True)}
    s = pick(
        RoleName.VERIFY,
        (CLAUDE, AGY, CLAUDE_ALT),
        statuses=st,
        bundles=bundles,
        build_identity=("anthropic", CLAUDE.model),
    )
    assert isinstance(s, Selection)
    assert s.offering is CLAUDE and s.diversity is Diversity.SAME_MODEL_FRESH
    assert s.satisfies_decision3 is False and "대기" in s.note_ko
    assert s.earliest_reset == NOW + 600


def test_verify_compares_served_model_not_alias():
    # Build reported a served name with a suffix; the verify candidate requests the bare name.
    s = pick(RoleName.VERIFY, (CLAUDE, CLAUDE_ALT), build_identity=("anthropic", CLAUDE.model + "-20990101"))
    assert s.offering is CLAUDE_ALT and s.diversity is Diversity.SAME_VENDOR_DIFF_MODEL


def test_verify_exclude_ids_moves_to_next_verify_offering():
    # §5 verifier_error: same SHA on the next verify offering.
    s = pick(
        RoleName.VERIFY,
        (AGY, CLAUDE_ALT),
        build_identity=("anthropic", CLAUDE.model),
        exclude_ids={AGY.id},
    )
    assert s.offering is CLAUDE_ALT and any("제외" in r for r in s.skipped_ko)


def test_verify_without_build_identity_is_an_error():
    with pytest.raises(ValueError):
        pick(RoleName.VERIFY, (AGY,))


def test_verify_is_not_laddered():
    s = pick(RoleName.VERIFY, (AGY,), build_identity=("anthropic", "m"), size=Size.TRIVIAL, prior_failures=2)
    assert s.effort == "high" and s.step == 0


def test_diversity_function():
    assert diversity(("anthropic", "a"), ("google", "b")) is Diversity.CROSS_VENDOR
    assert diversity(("Anthropic", "a"), ("anthropic ", "b")) is Diversity.SAME_VENDOR_DIFF_MODEL
    assert diversity(("anthropic", "a-1"), ("anthropic", "A-1")) is Diversity.SAME_MODEL_FRESH
    assert diversity(("anthropic", "a-1-20990101"), ("anthropic", "a-1")) is Diversity.SAME_MODEL_FRESH
    # Unknown vendor never claims cross_vendor.
    assert diversity(("", "a"), ("google", "a")) is Diversity.SAME_MODEL_FRESH


def test_same_model_is_same_model_fresh_whatever_the_vendors_dn04():
    # A wrong vendor in aliases.toml must not turn a model judging its own work into
    # cross_vendor (decision 3): the model is compared first.
    assert diversity(("anthropic", "a"), ("google", "a")) is Diversity.SAME_MODEL_FRESH
    assert diversity(("anthropic", "opus"), ("google", "claude-opus-9-2099")) is Diversity.SAME_MODEL_FRESH
    assert diversity(("anthropic", "a-1"), ("google", "g-1")) is Diversity.CROSS_VENDOR
    # The verify pick follows it: the "google" offering serving the build's model is not
    # a cross-vendor judge, so the other Claude model is picked.
    mislabeled = off("agy", "google_plan", "opus_alias", CLAUDE.model, "high", "google", G_OWNER)
    s = pick(RoleName.VERIFY, (mislabeled, CLAUDE_ALT), build_identity=("anthropic", CLAUDE.model))
    assert s.offering is CLAUDE_ALT and s.diversity is Diversity.SAME_VENDOR_DIFF_MODEL
    s = pick(RoleName.VERIFY, (mislabeled,), build_identity=("anthropic", CLAUDE.model))
    assert s.diversity is Diversity.SAME_MODEL_FRESH and not s.satisfies_decision3


def test_same_model_prefix_rule():
    assert same_model("m-2", "m-2@latest")
    assert not same_model("m-2", "m-21")
    assert not same_model("m-2", "n-2")
    assert not same_model("", "x")


# ------------------------------------------------------------------ effort ladder


def efforts(size, offerings, n):
    out = []
    for k in range(n):
        s = pick(offerings=offerings, size=size, prior_failures=k)
        out.append((s.offering.id, s.effort))
    return out


def test_small_starts_one_below_then_effort_then_vendor():
    got = efforts(Size.SMALL, (CLAUDE, AGY), 6)
    assert got == [
        (CLAUDE.id, "medium"),
        (CLAUDE.id, "high"),
        (AGY.id, "high"),  # DN-23: another model by the third attempt
        (CLAUDE.id, "xhigh"),
        (AGY.id, "xhigh"),
        (AGY.id, "xhigh"),  # past the end: last step again
    ]


def test_another_model_within_three_strikes_dn23():
    """Owner decision 2026-12-07: effort one step up, then another model, then another
    company. Three strikes hold the lineage (§5), so steps 0-2 are all a card gets."""
    for size in Size:
        for offerings in ((CLAUDE, AGY), (CLAUDE, CLAUDE_ALT, AGY), (AGY, CLAUDE)):
            got = [pick(offerings=offerings, size=size, prior_failures=k).offering for k in range(3)]
            assert got[0] is got[1] and got[2].model != got[0].model, (size, got)
    # The first offering's effort rises one step at most before the model changes.
    steps = effort_ladder([CLAUDE, CLAUDE_ALT, AGY], Size.TRIVIAL)
    assert [(o.id, e) for o, e in steps[:4]] == [
        (CLAUDE.id, "medium"),
        (CLAUDE.id, "high"),
        (CLAUDE_ALT.id, "high"),  # another model of the vendor ...
        (AGY.id, "high"),  # ... then another company
    ]


def test_same_model_on_another_route_is_not_another_model_dn23():
    # agy calling the build's Claude model is the same model: the third step skips it.
    agy_opus = off("agy", "google_plan", "opus", CLAUDE.model, "high", "anthropic", G_OWNER)
    steps = effort_ladder([CLAUDE, agy_opus, AGY], Size.STANDARD)
    assert [(o.id, e) for o, e in steps[:3]] == [(CLAUDE.id, "high"), (CLAUDE.id, "xhigh"), (AGY.id, "high")]


def test_one_offering_only_climbs_effort():
    assert efforts(Size.SMALL, (CLAUDE,), 4) == [
        (CLAUDE.id, "medium"),
        (CLAUDE.id, "high"),
        (CLAUDE.id, "xhigh"),
        (CLAUDE.id, "xhigh"),
    ]


def test_trivial_also_starts_lower_standard_does_not():
    assert efforts(Size.TRIVIAL, (CLAUDE,), 1) == [(CLAUDE.id, "medium")]
    assert efforts(Size.STANDARD, (CLAUDE,), 1) == [(CLAUDE.id, "high")]
    assert efforts(Size.LARGE, (CLAUDE,), 1) == [(CLAUDE.id, "high")]


def test_model_before_vendor():
    got = efforts(Size.STANDARD, (CLAUDE, AGY, CLAUDE_ALT), 6)
    assert got == [
        (CLAUDE.id, "high"),
        (CLAUDE.id, "xhigh"),
        (CLAUDE_ALT.id, "high"),
        (AGY.id, "high"),
        (CLAUDE_ALT.id, "xhigh"),
        (AGY.id, "xhigh"),
    ]


def test_never_below_low_and_off_ladder_efforts():
    low = off("claude", "claude_plan", "default", "m", "low", "anthropic", A_OWNER)
    other = off("agy", "google_plan", "default", "g", None, "google", G_OWNER)
    steps = effort_ladder([low, other], Size.SMALL)
    assert [(o.id, e) for o, e in steps] == [
        (low.id, "low"),
        (low.id, "medium"),
        (other.id, None),
        (low.id, "high"),
        (low.id, "xhigh"),
    ]


def test_duplicate_steps_are_not_repeated():
    xhigh = off("claude", "claude_plan", "default", CLAUDE.model, "xhigh", "anthropic", A_OWNER)
    steps = effort_ladder([CLAUDE, xhigh], Size.STANDARD)
    assert [e for _, e in steps] == ["high", "xhigh"]


# ------------------------------------------------------------------ login seats (DN-20)


def test_login_seat_limit_per_home_only():
    assert login_seat_limit("per_home") == 1
    assert login_seat_limit("shared") is None and login_seat_limit("unknown") is None


def test_busy_login_home_delays_the_pick_without_a_person_dn20():
    # The router's own pick waits for its seat; it does not move to another offering.
    s = pick(offerings=(AGY, CLAUDE), size=Size.STANDARD, login_busy={"agy"})
    assert isinstance(s, NoSelection) and s.login_wait and s.earliest_reset is None
    assert s.reasons_ko == (f"{AGY.id}: agy 로그인 홈이 사용 중",)
    s = pick(offerings=(CLAUDE, AGY), size=Size.STANDARD, login_busy={"agy"})
    assert isinstance(s, Selection) and s.offering is CLAUDE  # agy is not the pick
    s = pick(offerings=(CLAUDE, AGY), size=Size.STANDARD, prior_failures=2, login_busy={"agy"})
    assert isinstance(s, NoSelection) and s.login_wait  # the ladder's step 2 is agy
    # A judge keeps its §8.4 choice: the cross-vendor agy waits, Claude alt_tier is not used.
    s = pick(
        RoleName.VERIFY, (CLAUDE_ALT, AGY), build_identity=("anthropic", CLAUDE.model), login_busy={"agy"}
    )
    assert isinstance(s, NoSelection) and s.login_wait
    # A disabled offering is not a login wait.
    st = {AGY.id: OfferingStatus(offering_id=AGY.id, disabled=True)}
    s = pick(offerings=(AGY,), statuses=st, login_busy={"agy"})
    assert isinstance(s, NoSelection) and not s.login_wait


# ------------------------------------------------------------------ cross verifier (DN-24)


def test_lacks_cross_verifier():
    assert lacks_cross_verifier(CLAUDE, [CLAUDE])
    assert lacks_cross_verifier(CLAUDE, [])
    assert not lacks_cross_verifier(CLAUDE, [CLAUDE, AGY])
    mislabeled = off("agy", "google_plan", "x", CLAUDE.model, "high", "google", G_OWNER)
    assert lacks_cross_verifier(CLAUDE, [mislabeled])


def test_negative_prior_failures_rejected():
    with pytest.raises(ValueError):
        pick(prior_failures=-1)


# ------------------------------------------------------------------ infra breaker

KEY = ("2.1.0", "claude_plan", "cred-1")


def test_breaker_trips_after_three_infra_failures_on_different_cards():
    b = InfraBreaker()
    assert not b.record(KEY, "C1", Outcome.TRANSIENT, NOW)
    assert not b.record(KEY, "C2", Outcome.TIMEOUT_INFRA, NOW + 1)
    assert b.record(KEY, "C3", Outcome.TRANSIENT, NOW + 2)
    assert b.is_tripped(KEY) and b.is_open(KEY, NOW + 3)
    other = ("2.1.0", "google_plan", "cred-2")
    assert not b.is_open(other, NOW + 3)


def test_breaker_same_card_counts_once():
    b = InfraBreaker()
    for _ in range(5):
        assert not b.record(KEY, "C1", Outcome.TRANSIENT, NOW)
    assert b.streak(KEY) == 1 and not b.is_tripped(KEY)


@pytest.mark.parametrize("neutral", [Outcome.RESOURCE_PRESSURE, Outcome.SUPERSEDED])
def test_breaker_ignores_resource_pressure_and_superseded(neutral):
    b = InfraBreaker()
    b.record(KEY, "C1", Outcome.TRANSIENT, NOW)
    b.record(KEY, "C2", Outcome.TRANSIENT, NOW)
    assert not b.record(KEY, "C9", neutral, NOW)
    assert b.streak(KEY) == 2  # neither counted nor reset
    assert b.record(KEY, "C3", Outcome.TRANSIENT, NOW)


@pytest.mark.parametrize("ok", [Outcome.SUCCEEDED, Outcome.TASK_FAIL])
def test_breaker_success_resets(ok):
    b = InfraBreaker()
    b.record(KEY, "C1", Outcome.TRANSIENT, NOW)
    b.record(KEY, "C2", Outcome.TRANSIENT, NOW)
    b.record(KEY, "C3", ok, NOW)
    assert b.streak(KEY) == 0
    assert not b.record(KEY, "C4", Outcome.TRANSIENT, NOW)


def test_breaker_retest_after_interval():
    b = InfraBreaker(retest_after_s=600)
    for i in range(3):
        b.record(KEY, f"C{i}", Outcome.TRANSIENT, NOW)
    assert b.is_open(KEY, NOW + 599)
    assert not b.is_open(KEY, NOW + 600)  # one retest may start
    assert b.record(KEY, "C9", Outcome.TRANSIENT, NOW + 600)  # failed retest re-trips at once
    assert b.is_open(KEY, NOW + 700)
    b.record(KEY, "C10", Outcome.SUCCEEDED, NOW + 1300)
    assert not b.is_tripped(KEY)


# ------------------------------------------------------------------ reset pacing


def windows_ok(times, per_min):
    times = sorted(times)
    for i, t in enumerate(times):
        inside = [u for u in times[i:] if u < t + 60.0]
        if len(inside) > per_min:
            return False
    return True


@pytest.mark.parametrize("n", [1, 3, 5, 10, 37, 100])
@pytest.mark.parametrize("seed", [0, 1, 2, 3])
def test_release_plan_at_most_20_percent_per_minute_with_jitter(n, seed):
    ids = [f"A{i}" for i in range(n)]
    plan = release_plan(ids, NOW, random.Random(seed))
    assert sorted(a for a, _ in plan) == sorted(ids)
    times = [t for _, t in plan]
    assert times == sorted(times)
    per_min = max(1, int(0.2 * n))
    assert windows_ok(times, per_min)
    assert all(t >= NOW for t in times)
    # Each release is at most 120 s jitter past its minute slot (shifted by the window rule).
    for j, t in enumerate(times):
        assert t <= NOW + 120.0 + 60.0 * (j // per_min) + 1e-6
    # The first minute's share starts within the jitter range.
    assert times[0] <= NOW + 120.0


def test_release_plan_is_deterministic_for_a_seed_and_random_across_seeds():
    ids = [f"A{i}" for i in range(20)]
    a = release_plan(ids, NOW, random.Random(7))
    b = release_plan(ids, NOW, random.Random(7))
    c = release_plan(ids, NOW, random.Random(8))
    assert a == b and a != c


def test_release_plan_empty_and_duplicates():
    assert release_plan([], NOW, random.Random(0)) == []
    assert len(release_plan(["A1", "A1", "A2"], NOW, random.Random(0))) == 2
