"""WAITING -> READY -> RUNNING and the attempt result (DESIGN §3.1, §4.3, §5, §10, §17.3).

Mixin of ``orch.manager.core.Manager``; every method runs on the main thread
except ``_attempt_job``, which runs on a worker thread and only posts its result.
"""

from __future__ import annotations

import dataclasses
import re
from collections.abc import Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from orch import acceptance, admission, creds, events, gitops, handoff, ids, pipeline, protected, router
from orch import cards as cards_mod
from orch import problem_codes as pc
from orch.acceptance import PinError
from orch.attempt import (
    AttemptPlan,
    AttemptSetupError,
    SpawnInfo,
    remove_worktree,
    run_attempt,
    write_deny_globs,
)
from orch.cards import _same_test
from orch.checks import RUNNER_TEST_NAME_GLOBS as RUNNER_TEST_NAME_GLOBS
from orch.checks import runs_as_test as runs_as_test
from orch.control.schema import DOCKER_KINDS
from orch.gitops import Canonical, RepoLockTimeout
from orch.handoff import STATUS_BLOCKED, strip_controls
from orch.human.render import SHED_WASTE_KV
from orch.manager.places import MAC_PLACE
from orch.manager.repos import (
    ACTIVE_STATES,
    MAIN_REF,
    WIP_REF_PREFIX,
    build_cards_of,
    criterion_from_json,
    deps_ready,
    goal_acceptance,
    goal_pre_build_base,
    kv_full_test,
    kv_handoff,
    kv_infra,
    kv_judge_target,
    kv_pc_streak,
    last_success,
    load_card_pin,
    test_card_ids,
)
from orch.model import (
    KIND_ROLE,
    TERMINAL_CARD_STATES,
    AttemptRecord,
    Card,
    CardKind,
    CardState,
    DoneCriterion,
    GoalState,
    HoldFingerprint,
    HoldKind,
    NoticeKind,
    Offering,
    RoleName,
)
from orch.proc import StopReason
from orch.router import DisableOffering, NoSelection, OfferingStatus, Selection, SetExhausted
from orch.store import repo as store
from orch.types import Init, Outcome

#: §5: three counted failures in a row hold the lineage.
STRIKES_TO_HOLD = 3
#: OWNER-OK 2026-12-06: this many uncounted retries in a row on one card hold the card
#: (transient / timeout_infra / policy_block attempts, R2 infra errors, setup errors,
#: results dropped for a leak). The merge path holds after as many
#: (``merging.MERGE_INFRA_HOLD_AFTER``).
INFRA_HOLD_AFTER = 5
#: P1a-DEFAULT: §5 "백오프": after the n-th uncounted infra retry in a row the card
#: waits INFRA_BACKOFF_S * 2**(n-1) before it starts again (30, 60, 120, then 240 s).
#: The merge path waits the same way.
INFRA_BACKOFF_S = 30.0
#: P1a-DEFAULT: the main thread waits this long for the repository lock when it
#: computes an attempt's start tree; on timeout the repo's cards wait for the next tick.
START_LOCK_TIMEOUT_S = 2.0
NO_CHANGE_REASON = "변경 없음"
#: DN-16: the one conditional fix started from the judged candidate and left it unchanged.
FIX_NO_CHANGE_REASON = "조건부 통과 수정인데 판정받은 후보에서 바꾼 것이 없음"
LEAK_DISABLED_REASON = "등록된 자격증명이 작업 출력에 보여 껐습니다"
SHUTDOWN_REASON = "관리 프로그램 종료로 멈춤"
REPO_LOCKED_REASON = "저장소가 잠겨 있어 다음에 시작합니다"
RELEASE_WAIT_REASON = "한도가 풀린 뒤 차례를 기다립니다"
INFRA_HOLD_PREFIX = "인프라 반복 실패"
LEAK_RETRY_REASON = "출력에서 비밀값이 보여 결과를 버림"
LEAK_HOLD_PREFIX = "비밀값 반복 노출"
#: Told to the next worker after a result was dropped for a leak (§6.4, §10).
LEAK_HANDOFF_REASON = (
    "출력이나 바꾼 파일에 비밀값 모양 문자열이 보여 결과를 버렸습니다. "
    "비밀값 모양 문자열을 출력하거나 파일에 쓰지 마세요"
)
POLICY_BLOCK_MOVED = "내용 거절(policy_block): 다른 회사 offering으로 넘김"
POLICY_BLOCK_HOLD = "내용 거절(policy_block): 넘길 다른 회사 offering이 없음"
BREAKER_REASON = "인프라 차단기: 여러 카드에서 인프라 실패가 이어져 잠시 끔"
#: P1a-DEFAULT: a keychain that did not answer (locked, an access dialog open) pauses
#: the offerings of that credential (one ``limit_owner``), not the card:
#: KEYCHAIN_BACKOFF_S * 2**(n-1) after the n-th failure in a row, at most
#: KEYCHAIN_BACKOFF_MAX_S. No card counts it toward its infra hold, and one WARN is
#: emitted when the pause starts.
KEYCHAIN_BACKOFF_S = 30.0
KEYCHAIN_BACKOFF_MAX_S = 600.0
KEYCHAIN_WAIT_REASON = "키체인이 응답하지 않아 잠시 쉼"
#: DN-18: a build card's pinned tests import a module it cannot make.
UNBUILDABLE_IMPORT_KO = (
    "고정된 수락 테스트가 가져오는 모듈이 시작 트리에 없고, 이 카드나 먼저 끝나는 카드의 owns_paths로도 "
    "만들 수 없습니다. owns_paths나 depends_on을 고치거나 테스트를 다시 쓰세요"
)
#: P1a-DEFAULT: at most this many pinned Python files are read for that check.
IMPORT_SCAN_FILES_MAX = 50
#: P1a-DEFAULT (§3.2 item 6, 2026-12-08): told to the end-to-end card's worker when a build
#: card of its goal is already on the attempt base; the checks then red-check its tests on
#: that base with the goal's build work undone (``repos.e2e_red_base``), whatever the worker does.
E2E_RED_BASE_KO = (
    "이 목표의 build 카드가 이미 main에 병합되어 있다. red 확인은 이 작업이 시작한 main에서 "
    "이 목표 build 카드들의 owns_paths만 병합 전으로 되돌린 트리에서 돌리므로, 테스트는 그 트리에서 "
    "문법·임포트 오류 없이 수집되고 실패해야 한다. build가 만든 모듈·함수는 파일 맨 위가 아니라 "
    "테스트 함수 안에서 import한다."
)
#: Detection problems that may pass by themselves (a slow ``--version``, EAGAIN on
#: spawn): the card retries elsewhere and the harness stays on (§4.7, §5).
TRANSIENT_DETECT_CODES = frozenset({pc.DETECT_TIMEOUT, pc.EXE_LAUNCH_FAILED})
#: kv key of the worktrees kept after a failed final snapshot: {attempt id: {card, at}}.
KEPT_WORKTREES_KV = "attempts:kept_worktrees"
#: P1a-DEFAULT: a kept worktree is removed once its card is merged or cancelled, or
#: after this long (the ATTEMPT_FINISHED event names it, for a person to look at).
KEPT_WORKTREE_TTL_S = 24 * 3600.0
#: P1a-DEFAULT: the §17.3 disk-floor reclaim (wip refs and worktrees of finished cards,
#: then git repack/prune) runs at most this often while admission is refused for disk.
DISK_RECLAIM_EVERY_S = 10 * 60.0
#: DN-22: every owns_paths entry of the card is wholly ignored (gitops.wholly_ignored):
#: no snapshot could collect its work, so it is held before a paid run.
OWNS_IGNORED_KO = "고칠 수 있는 경로가 모두 .gitignore로 무시되어 작업 결과를 가져갈 수 없습니다"
#: P1a-DEFAULT (DN-03): at most this many scope_violation events per snapshot (the last
#: one carries "more"); the attempt's stored scope facts keep up to store.SCOPE_FACTS_MAX.
SCOPE_EVENTS_MAX = 10
_OID_RE = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}")
_NUMBER_RE = re.compile(r"\d+(?:\.\d+)?")


class HarnessUnavailable(Exception):
    """``exe_for`` gave no pinned CLI for the harness (detection failed, §4.7): every
    offering of that harness is turned off and the router moves on (§5). A
    ``transient`` failure (only TRANSIENT_DETECT_CODES) turns nothing off: the card
    retries on another offering."""

    def __init__(self, harness: str, detail: str, *, transient: bool = False) -> None:
        super().__init__(f"{harness}: {detail}")
        self.harness = harness
        self.detail = detail
        self.transient = transient

    @classmethod
    def from_error(cls, harness: str, err: BaseException) -> HarnessUnavailable:
        """From an ``exe_for`` error: its problem codes are ``err.problems`` when the
        error carries them, else the ``"<harness>: code; code"`` text of ``PinnedExe``."""
        detail = str(err) or type(err).__name__
        problems = getattr(err, "problems", None)
        if problems:
            codes = {str(getattr(p, "code", p)) for p in problems}
        else:
            tail = detail.partition(": ")[2] if detail.startswith(f"{harness}: ") else ""
            codes = {c.strip() for c in tail.split(";") if c.strip()}
        return cls(harness, detail, transient=bool(codes) and codes <= TRANSIENT_DETECT_CODES)


@dataclass
class _RetryState:
    """Main-thread memory of one card's uncounted retries. Every change is written to
    ``card_retry`` (``_persist_retry``, DN-07) and start-up recovery reads it back with
    the expired parts dropped; the count itself is in kv."""

    #: Manager time before which the card does not start again (§5 "백오프").
    not_before: float = 0.0
    #: Offerings that just failed with an infra outcome: skipped while another is left
    #: (§5 "다른 runner나 offering").
    avoid: set[str] = field(default_factory=set)
    #: Vendors that refused the card's content: never sent again (§5 policy_block).
    blocked_vendors: set[str] = field(default_factory=set)


class _CardsById(Mapping[str, Card]):
    """Cards read by id on first use: ``deps_ready`` reads only a card's dependencies,
    so the repo's whole card history is not loaded every tick."""

    def __init__(self, conn: Any) -> None:
        self._conn = conn
        self._seen: dict[str, Card | None] = {}

    def __getitem__(self, card_id: str) -> Card:
        if card_id not in self._seen:
            self._seen[card_id] = store.get_card(self._conn, card_id)
        card = self._seen[card_id]
        if card is None:
            raise KeyError(card_id)
        return card

    def __iter__(self) -> Iterator[str]:
        return iter([k for k, v in self._seen.items() if v is not None])

    def __len__(self) -> int:
        return sum(1 for v in self._seen.values() if v is not None)


def _card_key(card: Card) -> tuple[float, int]:
    return (card.created_at or 0.0, ids.parse_id(card.id, ids.Kind.CARD)[1])


class _ScopeRules:
    """DN-03: the §8.1 item 1 path rules (``pipeline.scope_violations``) on an attempt's
    snapshots, on the collector thread and then the attempt's worker thread (they never
    overlap: the collector is joined before ``run_attempt`` returns). Git reads only,
    never the DB. The start tree's ``pytest_collect`` runs once, on the main thread when
    the attempt starts (``collect``; DN-33 deny rules read it too), before the object is
    handed to the worker thread."""

    def __init__(
        self,
        canonical: Canonical,
        card: Card,
        start_tree: str,
        acceptance_paths: Sequence[str],
        full_test: DoneCriterion | None,
    ) -> None:
        self.canonical = canonical
        self.card = card
        self.start_tree = start_tree
        self.acceptance_paths = tuple(acceptance_paths)
        self.full_test = full_test
        self._collect: pipeline.PytestCollect | None = None

    def collect(self, log: Any) -> pipeline.PytestCollect | None:
        """The start tree's ``pytest_collect`` (read once); None when git failed (asked
        again next time). The attempt's write-deny globs read it too (DN-33)."""
        if self._collect is None:
            try:
                extra = (self.full_test,) if self.full_test is not None else ()
                criteria = (*self.card.spec.done_criteria, *extra)
                self._collect = pipeline.pytest_collect(self.canonical, self.start_tree, criteria=criteria)
            except Exception as e:
                log(f"pytest config of {self.card.id} on {self.start_tree[:12]} not read: {e!r}")
        return self._collect

    def violations(self, tree: str, log: Any) -> tuple[tuple[str, str], ...] | None:
        """(rule, path) pairs of ``tree``; None when git failed (the check after the run
        stays the canonical one, so nothing is recorded for that snapshot)."""
        collect = self.collect(log)
        if collect is None:
            return None
        try:
            return pipeline.scope_violations(
                self.canonical,
                card=self.card,
                from_tree=self.start_tree,
                to_tree=tree,
                acceptance_paths=self.acceptance_paths,
                collect=collect,
            )
        except Exception as e:
            log(f"scope rules of {self.card.id} on {tree[:12]} not run: {e!r}")
            return None


def cap_scope_pairs(pairs: Iterable[tuple[str, str]]) -> tuple[tuple[tuple[str, str], ...], int]:
    """DN-03, off the main thread: the first ``store.SCOPE_FACTS_MAX`` (rule, path) pairs
    in sort order and how many there were, so the main thread never sorts or stores an
    unbounded list (a worker can leave up to ``gitops.DEFAULT_MAX_FILES`` stray files)."""
    unique = sorted({(str(a), str(b)) for a, b in pairs})
    return tuple(unique[: store.SCOPE_FACTS_MAX]), len(unique)


class ScheduleMixin:
    # ------------------------------------------------------------------ helpers

    def set_card_state(
        self,
        card: Card,
        state: CardState,
        *,
        expect: Any = None,
        reason: str | None = None,
        level: events.Level = events.Level.INFO,
        payload: dict[str, Any] | None = None,
    ) -> bool:
        with self.conn:
            ok = store.set_card_state(self.conn, card.id, state, expect=expect, now=self.now())
            if ok:
                p: dict[str, Any] = {"state": state.value}
                if reason:
                    p["reason"] = reason[:300]
                p.update(payload or {})
                self.emit(events.Kind.CARD_STATE, level, subjects=self.card_subjects(card), payload=p)
        return ok

    def hold_one(
        self,
        card: Card,
        why: str,
        *,
        level: events.Level = events.Level.WARN,
        kind: HoldKind | None = None,
        fingerprint: HoldFingerprint | None = None,
        facts: Mapping[str, Any] | None = None,
        **subjects: str | None,
    ) -> bool:
        """Hold one card with a HELD event. ``kind``, ``fingerprint`` and ``facts`` are
        stored with the hold (DB schema 3, ``store.hold_card``); the event names the kind.
        A card problem gets the fingerprint of what was true (``hold_fingerprint``), so an
        unhold with nothing changed is refused (DN-02)."""
        if kind is HoldKind.CARD_PROBLEM and fingerprint is None:
            fingerprint = self.hold_fingerprint(card)
        with self.conn:
            ok = store.hold_card(
                self.conn, card.id, why[:300], kind=kind, fingerprint=fingerprint, facts=facts, now=self.now()
            )
            if ok:
                payload: dict[str, Any] = {"reason": why[:300]}
                if kind is not None:
                    payload["kind"] = HoldKind(kind).value
                self.emit(
                    events.Kind.HELD,
                    level,
                    subjects=self.card_subjects(card, **subjects),
                    payload=payload,
                )
                store.clear_card_retry(self.conn, card.id)  # its persisted copy (schema 3)
        if ok:
            # After an unhold the person's decision starts the card afresh.
            self._retry_states().pop(card.id, None)
        return ok

    def hold_fingerprint(self, card: Card, *, base_tree: str | None = None) -> HoldFingerprint:
        """What a card-problem hold depends on (DN-02, owner 2026-12-07): the stored card,
        canonical main's tree, the applied control snapshot, the pinned acceptance ref the
        card runs with and the applied R2 places' images. Main thread; one git read of
        main. ``base_tree`` is used when main cannot be read (None: unknown)."""
        try:
            canonical = self.canonical(card.repo_id)
            main = canonical.ref_value(MAIN_REF)
            if main is not None:
                base_tree = canonical.tree_of(main)
        except Exception as e:  # unknown main: the caller's value stands
            self._log(f"main of {card.repo_id} not read for a hold fingerprint: {e!r}")
        snap = store.latest_policy_snapshot(self.conn)
        acc_ref = card.acceptance_ref
        if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
            tcard = store.get_card(self.conn, card.spec.acceptance.card)
            acc_ref = tcard.acceptance_ref if tcard is not None else None
        hosts = self.config.hosts.values() if self.config is not None else ()
        images = []
        for h in hosts:
            if h.enabled and h.kind in DOCKER_KINDS:
                # The image id the last readiness check saw (a rebuild under the same tag
                # changes it); the configured tag until a check has run.
                rec = store.get_r2_place(self.conn, h.id)
                images.append((h.id, rec.image_id if rec is not None and rec.image_id else h.r2_image or ""))
        return HoldFingerprint(
            spec_sha256=store.card_spec_sha256(card.spec),
            base_tree=base_tree,
            policy_hash=snap.hash if snap is not None else None,
            acceptance_ref=acc_ref,
            r2_images=images,
        )

    def reset_strikes_for(self, card: Card) -> bool:
        """A merge or a pin of ``card`` clears the open strikes of its lineage it answers
        (§5 "쉬운 형제가 통과해서 초기화되지는 않는다", DN-30): the strike was this
        card's, or ``card`` is a build card whose acceptance test ids cover the struck
        card's test ids. Strikes of other cards stay open. P1a-DEFAULT: a plan card clears
        none (§9.3: a change to the criteria of a failing lineage does not); a strike
        counted before DB schema 3 (no card recorded), or one of a card that is now
        merged or cancelled (it can never answer it itself), is answered by any other
        card, so the streak carries over a re-plan but never stays open for good.
        Inside or outside ``with conn``. True when every open strike was cleared."""
        rows = store.open_strikes(self.conn, card.lineage_id)
        if not rows or card.spec.kind is CardKind.PLAN:
            return False
        acc = card.spec.acceptance
        covers = acc.test_ids if card.spec.kind is CardKind.BUILD and acc is not None else ()
        gone: dict[str, bool] = {}

        def orphan(card_id: str) -> bool:
            if card_id not in gone:
                c = store.get_card(self.conn, card_id)
                gone[card_id] = c is None or c.state in (CardState.MERGED, CardState.CANCELLED)
            return gone[card_id]

        def answered(r: store.StrikeRecord) -> bool:
            if r.card_id is None or r.card_id == card.id:
                return True
            if bool(r.test_ids) and all(any(_same_test(b, t) for b in covers) for t in r.test_ids):
                return True
            return orphan(r.card_id)

        done = [r.id for r in rows if answered(r)]
        if done:
            with self.conn:
                store.clear_strikes(self.conn, card.lineage_id, done, now=self.now())
        return len(done) == len(rows)

    def strike(
        self, card: Card, reason: str, *, attempt_id: str | None = None, verdict_id: str | None = None
    ) -> int:
        """A counted failure (§5): the card goes back to READY, or at three in a row the
        lineage and its waiting cards are held with a HIGH event. The strike row names
        the card and its test ids (a non-e2e test card: the ids its build cards expect),
        which decide what restarts the streak (``reset_strikes_for``)."""
        now = self.now()
        acc = card.spec.acceptance
        test_ids = acc.test_ids if acc is not None else ()
        if card.spec.kind is CardKind.TEST and not card.spec.end_to_end:
            test_ids = test_card_ids(card, store.list_cards(self.conn, repo_id=card.repo_id))
        with self.conn:
            n = store.add_strike(
                self.conn,
                card.lineage_id,
                card_id=card.id,
                test_ids=test_ids,
                attempt_id=attempt_id,
                verdict_id=verdict_id,
                reason=reason[:300],
                now=now,
            )
            if n >= STRIKES_TO_HOLD:
                why = f"3연속 실패: {reason}"[:300]
                store.hold_lineage(self.conn, card.lineage_id, why, now=now)
                held: list[str] = []
                for c in store.list_cards(self.conn, lineage_id=card.lineage_id):
                    if c.id == card.id or c.state in (CardState.WAITING, CardState.READY):
                        if store.hold_card(self.conn, c.id, why, kind=HoldKind.STRIKES, now=now):
                            held.append(c.id)
                self.emit(
                    events.Kind.HELD,
                    events.Level.HIGH,
                    subjects=self.card_subjects(card, attempt=attempt_id, verdict=verdict_id),
                    payload={"strikes": n, "reason": reason[:300], "cards": held},
                )
            else:
                store.set_card_state(self.conn, card.id, CardState.READY, now=now)
                self.emit(
                    events.Kind.CARD_STATE,
                    events.Level.WARN,
                    subjects=self.card_subjects(card, attempt=attempt_id, verdict=verdict_id),
                    payload={"state": CardState.READY.value, "reason": reason[:300], "strikes": n},
                )
        return n

    def infra_retry(
        self,
        card: Card,
        reason: str,
        *,
        attempt_id: str | None = None,
        avoid_offering: str | None = None,
        backoff: bool = True,
        hold_prefix: str = INFRA_HOLD_PREFIX,
    ) -> None:
        """Not counted (§5), but INFRA_HOLD_AFTER in a row hold the card with a HIGH
        event (P1a-DEFAULT). Otherwise the card goes back to READY after a backoff
        (``INFRA_BACKOFF_S``), and ``avoid_offering`` is skipped on its next pick while
        another offering is left (§5 "백오프 후 다른 runner나 offering")."""
        with self.conn:
            n = int(store.kv_get(self.conn, kv_infra(card.id), 0) or 0) + 1
            store.kv_set(self.conn, kv_infra(card.id), n, now=self.now())
            if n >= INFRA_HOLD_AFTER:
                store.kv_set(self.conn, kv_infra(card.id), 0, now=self.now())
                self.hold_one(
                    card,
                    f"{hold_prefix}: {reason}",
                    level=events.Level.HIGH,
                    kind=HoldKind.INFRA,
                    attempt=attempt_id,
                )
                return
            self.set_card_state(card, CardState.READY, reason=reason, level=events.Level.WARN)
        rs = self._retry_for(card.id)
        if avoid_offering is not None:
            rs.avoid.add(avoid_offering)
        if backoff:
            self.infra_backoff(card.id, n)  # persists the state
        else:
            self._persist_retry(card.id)

    def reset_infra(self, card_id: str) -> None:
        with self.conn:
            store.kv_set(self.conn, kv_infra(card_id), 0, now=self.now())
        rs = self._retry_states().get(card_id)
        if rs is not None:
            rs.not_before, rs.avoid = 0.0, set()
            self._persist_retry(card_id)

    def infra_backoff(self, card_id: str, n: int) -> float:
        """Wait the card out after its n-th uncounted infra retry in a row (§5 "백오프");
        the attempt and merge paths both use it. Returns the manager time it waits until."""
        rs = self._retry_for(card_id)
        rs.not_before = max(rs.not_before, self.now() + INFRA_BACKOFF_S * 2 ** (max(1, n) - 1))
        self._persist_retry(card_id)
        return rs.not_before

    def _persist_retry(self, card_id: str) -> None:
        """Write the card's retry memory and judge exclusions to ``card_retry`` (DN-07), so a
        restart keeps them: a vendor that refused the content is never asked again (§5
        policy_block), and a backoff or an exclusion ends at the same wall-clock time.
        Nothing left: the row goes. A card id with no card row is kept in memory only.
        Main thread."""
        rs = self._retry_states().get(card_id)
        if store.get_card(self.conn, card_id) is None:
            return
        with self.conn:
            store.save_card_retry(
                self.conn,
                card_id,
                blocked_vendors=rs.blocked_vendors if rs is not None else (),
                avoid=rs.avoid if rs is not None else (),
                not_before=rs.not_before if rs is not None else 0.0,
                judge_excluded=self.judge_excluded.get(card_id),
                now=self.now(),
            )

    def forget_retry(self, card_id: str) -> None:
        """A merged or cancelled card's retry memory and judge exclusions go, in memory and
        in ``card_retry`` (DN-07). Main thread."""
        self._retry_states().pop(card_id, None)
        self.judge_excluded.pop(card_id, None)
        with self.conn:
            store.clear_card_retry(self.conn, card_id)

    def backoff_left(self, card_id: str, now: float) -> float:
        """Seconds the card still waits after an infra retry (0: none)."""
        rs = self._retry_states().get(card_id)
        return max(0.0, rs.not_before - now) if rs is not None else 0.0

    # Main-thread state the Manager does not declare (the mixin creates it on first use).

    def _retry_states(self) -> dict[str, _RetryState]:
        states = getattr(self, "_retry_by_card", None)
        if states is None:
            states = self._retry_by_card = {}
        return states

    def _retry_for(self, card_id: str) -> _RetryState:
        return self._retry_states().setdefault(card_id, _RetryState())

    def person_waits(self) -> set[str]:
        """READY cards the last scheduling pass found waiting on the person: their lineage
        is held, or no offering of their role can run without one (turned off, stopped,
        none in routes.toml) and no limit resets by itself. The Mac may sleep for these
        (owner decision 5)."""
        waits = getattr(self, "_person_wait", None)
        if waits is None:
            waits = self._person_wait = set()
        return waits

    def _needs_person(self, card: Card, sel: NoSelection, statuses: Mapping[str, OfferingStatus]) -> bool:
        """``sel`` (nothing usable for ``card``) lasts until the person acts: no limit
        reset ahead and no offering only paused for a while (breaker, keychain)."""
        if sel.earliest_reset is not None or sel.login_wait:
            return False  # a limit resets, or a login home frees itself (DN-20)
        role = KIND_ROLE[card.spec.kind]
        offerings = self.config.routes.get(role, ()) if self.config is not None else ()
        passing = (BREAKER_REASON, KEYCHAIN_WAIT_REASON)
        return not any(
            (st := statuses.get(o.id)) is not None and st.disabled_reason in passing for o in offerings
        )

    def _infra_breaker(self) -> router.InfraBreaker:
        """§5 인프라 차단기 (P1a-DEFAULT: in memory; a restart closes every breaker)."""
        br = getattr(self, "_breaker", None)
        if br is None:
            br = self._breaker = router.InfraBreaker()
        return br

    def _breaker_key(self, offering: Offering) -> router.BreakerKey:
        """(harness_version, route, credential); the credential of a P1a route is its
        account, named by ``limit_owner``. The version is the last one the harness reported."""
        versions: dict[str, str] = getattr(self, "_harness_versions", None) or {}
        return (
            f"{offering.harness} {versions.get(offering.harness) or '?'}",
            offering.route,
            offering.limit_owner,
        )

    def _record_breaker(self, ra: Any, card: Card, result: Any) -> None:
        """Feed the breaker with what the provider and the CLI did (the classification,
        not the manager's later reading of the result). Inside ``with conn``."""
        if result.cli_version:
            versions = getattr(self, "_harness_versions", None)
            if versions is None:
                versions = self._harness_versions = {}
            versions[ra.offering.harness] = result.cli_version
        key = self._breaker_key(ra.offering)
        if self._infra_breaker().record(key, card.id, result.classification.outcome, self.now()):
            self.emit(
                events.Kind.OFFERING_DISABLED,
                events.Level.WARN,
                subjects={"offering": ra.offering.id},
                payload={
                    "reason": BREAKER_REASON,
                    "temporary": True,
                    "retest_after_s": self._infra_breaker().retest_after_s,
                },
            )

    def _carry_handoff(self, card: Card) -> dict[str, Any]:
        """Facts of the last handoff that a stop or a dropped result does not change: the
        checks, the verdict and check report still in force, a live conditional fix list
        and the merge conflict the card is being reworked for (DN-31)."""
        prev = store.kv_get(self.conn, kv_handoff(card.id))
        if not isinstance(prev, dict):
            return {}
        keep = (
            "checks",
            "last_verdict",
            "check_report",
            handoff.HANDOFF_FIX_LIST,
            handoff.HANDOFF_MERGE_CONFLICT,
        )
        return {k: prev[k] for k in keep if prev.get(k)}

    def drop_stale_handoff(self, card_id: str) -> None:
        """A new PASS or a merge makes the stored handoff's verdict, check report and merge
        conflict stale (DN-31): they go, so a later stop, drop or conflict does not hand the
        next attempt an old FAIL as its previous attempt. A live conditional fix list
        stays. Main thread, inside or outside ``with conn``."""
        prev = store.kv_get(self.conn, kv_handoff(card_id))
        stale = ("check_report", handoff.HANDOFF_MERGE_CONFLICT)
        if not isinstance(prev, dict) or not (prev.get("last_verdict") or any(k in prev for k in stale)):
            return
        h = {k: v for k, v in prev.items() if k not in stale}
        h["last_verdict"] = None
        with self.conn:
            store.kv_set(self.conn, kv_handoff(card_id), h, now=self.now())

    def save_handoff(
        self,
        card: Card,
        *,
        head_sha: str | None = None,
        claims: Any = None,
        usage: store.AttemptUsage | None = None,
        outcome: str | None = None,
        reason: str | None = None,
        checks: tuple[handoff.CheckFact, ...] = (),
        verdict: Any = None,
        extra: dict[str, Any] | None = None,
    ) -> None:
        """The §10 handoff of the last attempt, for the next attempt's prompt."""
        n = len(store.list_attempts_for_card(self.conn, card.id))
        h = handoff.build_handoff(
            card_id=card.id,
            attempt=max(1, n),
            head_sha=head_sha,
            checks=checks,
            last_verdict=verdict,
            worker_claims=claims,
            spent=usage,
            last_outcome=outcome,
            last_reason=reason,
        )
        h.update(extra or {})
        with self.conn:
            store.kv_set(self.conn, kv_handoff(card.id), h, now=self.now())

    def wip_head(self, canonical: Canonical, attempt_id: str) -> str | None:
        try:
            return canonical.ref_value(WIP_REF_PREFIX + attempt_id)
        except Exception:
            return None

    def offering_statuses(self, stops: list[store.Stop]) -> dict[str, OfferingStatus]:
        """Disabled offerings, plus offerings and vendors the person stopped (§11.2)."""
        off = {s.target for s in stops if s.scope is store.StopScope.OFFERING}
        vendors = {s.target for s in stops if s.scope is store.StopScope.VENDOR}
        out: dict[str, OfferingStatus] = {}
        for st in store.list_offerings(self.conn):
            o = st.offering
            stopped = o.id in off or o.model_vendor in vendors
            out[o.id] = OfferingStatus(
                offering_id=o.id,
                disabled=st.disabled or stopped,
                disabled_reason=st.disabled_reason if st.disabled else ("사람이 멈춤" if stopped else None),
            )
            breaker = getattr(self, "_breaker", None)
            if (
                not out[o.id].disabled
                and breaker is not None
                and breaker.is_open(self._breaker_key(o), self.now())
            ):
                out[o.id] = OfferingStatus(offering_id=o.id, disabled=True, disabled_reason=BREAKER_REASON)
            paused = self._keychain_waits().get(o.limit_owner)
            if not out[o.id].disabled and paused is not None and paused[0] > self.now():
                out[o.id] = OfferingStatus(
                    offering_id=o.id, disabled=True, disabled_reason=KEYCHAIN_WAIT_REASON
                )
        return out

    # ------------------------------------------------------------------ cross verifier (DN-24)

    def no_cross_verifier(self, statuses: Mapping[str, OfferingStatus]) -> dict[str, str]:
        """Build offerings none of whose verify offerings of another model is left on ->
        their role (§8.4 decision 3, DN-24). Only build offerings are left out while this
        lasts (the costly runs, as DN-24 says); test and chore cards still run and their
        judges wait as before (§8.4).

        A verify offering counts as gone while the person stopped or turned it off, or
        harness drift (or another fault: a missing model, a leak) turned it off. A limit
        (exhausted, not disabled), a login wait (auth_invalid, the agy login), the infra
        breaker and a keychain pause do not count. ``policy apply`` already refuses a
        routes.toml where an offering has no such verifier at all."""
        from orch.manager.core import AGY_LOGIN_OFF_KO  # core imports this module

        login_wait = router.disable_reason_ko(Outcome.AUTH_INVALID)

        cfg = self.config
        if cfg is None:
            return {}

        def gone(o: Offering) -> bool:
            st = statuses.get(o.id)
            why = (st.disabled_reason or "") if st is not None else ""
            passing = why in (BREAKER_REASON, KEYCHAIN_WAIT_REASON, login_wait) or why.startswith(
                AGY_LOGIN_OFF_KO
            )
            return st is not None and st.disabled and not passing

        verifiers = [v for v in cfg.routes.get(RoleName.VERIFY, ()) if not gone(v)]
        builds = cfg.routes.get(RoleName.BUILD, ())
        return {o.id: RoleName.BUILD.value for o in builds if router.lacks_cross_verifier(o, verifiers)}

    def note_cross_verifiers(self, statuses: Mapping[str, OfferingStatus]) -> None:
        """The '교차 판정자 없음' to-do while ``no_cross_verifier`` is not empty (DN-24)."""
        lacking = self.no_cross_verifier(statuses)
        key = store.notice_key(NoticeKind.NO_CROSS_VERIFIER)
        if not lacking:
            store.clear_notice(self.conn, key)
            return
        names = ", ".join(sorted(lacking)[:5])
        text = (
            f"교차 판정자 없음: {names}의 결과를 판정할 다른 모델의 verify offering이 모두 "
            "꺼져 있습니다(사람이 멈춤·끔, CLI 이상). 그동안 이 build offering으로는 카드를 "
            "시작하지 않으며, 판정자를 다시 켜면 이어서 씁니다"
        )
        store.set_notice(self.conn, key, kind=NoticeKind.NO_CROSS_VERIFIER, text_ko=text, level="warn")

    def _keychain_waits(self) -> dict[str, tuple[float, int]]:
        """limit_owner (the credential's account) -> (paused until, failures in a row).
        Main-thread memory."""
        waits = getattr(self, "_keychain_wait", None)
        if waits is None:
            waits = self._keychain_wait = {}
        return waits

    def keychain_pause(self, offering: Offering, reason: str) -> None:
        """The keychain did not answer for ``offering`` (CredentialReadError): pause every
        offering of its credential with a growing backoff; one WARN when the pause
        starts. Inside or outside ``with conn``. For the judge path too."""
        waits = self._keychain_waits()
        until, failures = waits.get(offering.limit_owner, (0.0, 0))
        if until > self.now():
            return  # already paused: this attempt asked before the pause began
        n = failures + 1
        wait_s = min(KEYCHAIN_BACKOFF_S * 2 ** (n - 1), KEYCHAIN_BACKOFF_MAX_S)
        waits[offering.limit_owner] = (self.now() + wait_s, n)
        if n == 1:
            with self.conn:
                self.emit(
                    events.Kind.OFFERING_DISABLED,
                    events.Level.WARN,
                    subjects={"offering": offering.id, "limit_owner": offering.limit_owner},
                    payload={
                        "reason": f"{KEYCHAIN_WAIT_REASON}: {reason}"[:300],
                        "temporary": True,
                        "retest_after_s": wait_s,
                    },
                )

    def keychain_answered(self, offering: Offering) -> None:
        """A credential was read for the offering: its keychain pause ends."""
        self._keychain_waits().pop(offering.limit_owner, None)

    def apply_router_actions(
        self,
        offering: Offering,
        classification: Any,
        harness_version: str | None,
        *,
        started_at: float | None = None,
        run_id: str | None = None,
        login_home: Path | None = None,
    ) -> None:
        """Persist the router's reaction to an account/CLI outcome (§4.4, §5). Inside ``with conn``.

        ``offering`` is the launch snapshot and ``started_at`` when the run began: a
        disable that the stored offering has outgrown is skipped (``_stale_disable``).
        For a harness_drift, the offerings this run turned off (on until now) are kept
        under the harness with ``run_id`` (the attempt id, or ``judge:<attempt id>``) and
        the CLI version: a rollback of that version turns back on only those
        (``on_cli_rollback``). A vendor-forced update turns the harness off
        (``on_cli_upgrade``).
        ``login_home`` (the agy login home the run used) is for the Manager's override."""
        drift = getattr(classification, "outcome", None) is Outcome.HARNESS_DRIFT
        newly_off: list[str] = []
        all_offerings = self.config.offerings() if self.config is not None else ()
        actions = router.apply_classification(
            self.bundles,
            offering,
            classification,
            self.now(),
            all_offerings=all_offerings,
            harness_version=harness_version,
        )
        for act in actions:
            if isinstance(act, SetExhausted):
                # P1a-DEFAULT: limit_state.window_name is NOT NULL; no window is stored as "".
                store.set_exhausted(self.conn, act.limit_owner, act.window or "", act.until, now=self.now())
                self.emit(
                    events.Kind.OFFERING_EXHAUSTED,
                    events.Level.WARN,
                    subjects={"offering": offering.id, "limit_owner": act.limit_owner},
                    payload={"until": act.until, "window": act.window},
                )
            elif isinstance(act, DisableOffering):
                stale = self._stale_disable(act.offering_id, offering, started_at)
                if stale is not None:
                    self._log(f"offering {act.offering_id} not disabled ({act.reason_ko}): {stale}")
                    continue
                if drift:
                    st = store.get_offering(self.conn, act.offering_id)
                    if st is not None and not st.disabled:
                        newly_off.append(act.offering_id)
                store.disable_offering(self.conn, act.offering_id, act.reason_ko, now=self.now())
                self.emit(
                    events.Kind.OFFERING_DISABLED,
                    events.Level.WARN,
                    subjects={"offering": act.offering_id},
                    payload={"reason": act.reason_ko},
                )
            # DisableHarnessVersion comes with a DisableOffering for each offering of the harness.
        if drift:
            # Per run, with the version it launched (bounded): a rollback of that version
            # turns back on what its drifts turned off (Manager.on_cli_rollback).
            runs = self.drift_off.setdefault(offering.harness, {})
            key = run_id or ""
            runs.pop(key, None)
            runs[key] = (harness_version, frozenset(newly_off))
            while len(runs) > DRIFT_OFF_KEEP:
                runs.pop(next(iter(runs)))
        if getattr(classification, "cli_upgrade", False):
            self.on_cli_upgrade(offering, harness_version, str(getattr(classification, "reason", "")))

    def _stale_disable(self, offering_id: str, launched: Offering, started_at: float | None) -> str | None:
        """Why a DisableOffering from a run launched as ``launched`` at ``started_at`` no
        longer applies, else None.

        P1a-DEFAULT: an offering that is on is not turned off by a run older than the
        stored row: policy apply changed it since the launch (an alias fix: the failure
        was about the old model), or it was enabled or applied after the run began (a
        person's fix followed by `orch offering enable`). An offering already off is
        disabled again as before. The next run on the current row decides.
        """
        row = self.conn.execute(
            "SELECT disabled, updated_at FROM offerings WHERE id = ?", (offering_id,)
        ).fetchone()
        if row is None or row["disabled"]:
            return None
        if offering_id == launched.id:
            st = store.get_offering(self.conn, offering_id)
            if st is not None and st.offering != launched:
                return "the stored offering changed since the run was launched"
        if started_at is not None and row["updated_at"] is not None and float(row["updated_at"]) > started_at:
            return "the offering was enabled or applied after the run started"
        return None

    # ------------------------------------------------------------------ WAITING -> READY

    def _promote_waiting(self) -> None:
        self.sweep_kept_worktrees()
        waiting = store.list_cards(self.conn, states=[CardState.WAITING])
        if not waiting:
            return
        stops = self.stops()
        cards = _CardsById(self.conn)  # only the dependencies are read, not the repo's history
        for card in sorted(waiting, key=_card_key):
            goal = store.get_goal(self.conn, card.goal_id)
            if goal is None or goal.state is not GoalState.ACTIVE:
                continue
            lin = store.get_lineage(self.conn, card.lineage_id)
            if lin is None or lin.held or self.card_stopped(card.id, stops):
                continue
            if deps_ready(card, cards):
                self.set_card_state(card, CardState.READY, expect=CardState.WAITING)

    # ------------------------------------------------------------------ READY -> RUNNING

    def _attempt_pacer(self) -> router.ReleasePacer:
        """§4.4 pacing of READY cards that waited on an exhausted limit (P1a-DEFAULT: in
        memory, like the judges' pacer; a restart starts it over)."""
        pacer = self.__dict__.get("_attempt_release_pacer")
        if pacer is None:
            pacer = self.__dict__["_attempt_release_pacer"] = router.ReleasePacer()
        return pacer

    def _schedule(self) -> None:
        if self.paused() or self.full_stop() or self._stopping.is_set():
            return
        ready = store.list_cards(self.conn, states=[CardState.READY])
        pacer = self._attempt_pacer()
        pacer.retain(c.id for c in ready)
        stops = self.stops()
        statuses = self.offering_statuses(stops)
        self.note_cross_verifiers(statuses)
        if not ready:
            return
        active = store.list_cards(self.conn, states=ACTIVE_STATES)
        busy_lineages = {c.lineage_id for c in active}
        busy_paths = [c.spec.owns_paths for c in active]
        now = self.now()
        retry = self._retry_states()
        #: Repos whose lock timed out this tick: one wait per repo, not one per card.
        locked_repos: set[str] = set()
        #: §12 merge-queue back-pressure, read once per repo per tick.
        pressure: dict[str, str | None] = {}
        #: DN-19/DN-13: why no paid attempt of the repo may start (no R2 place ready,
        #: main's tests cannot be collected), read once per repo per tick.
        r2_gate: dict[str, str | None] = {}
        person = self.person_waits()
        person &= {c.id for c in ready}
        for card in sorted(ready, key=_card_key):
            person.discard(card.id)
            if self.card_stopped(card.id, stops):
                continue
            if card.lineage_id in busy_lineages:
                self.waiting_reason[card.id] = "같은 계보의 다른 카드가 진행 중입니다"
                continue
            if any(_overlap(card.spec.owns_paths, p) for p in busy_paths):
                self.waiting_reason[card.id] = "고치는 파일이 겹치는 카드가 진행 중입니다"
                continue
            if card.repo_id in locked_repos:
                self.waiting_reason[card.id] = REPO_LOCKED_REASON
                continue
            rs = retry.get(card.id)
            if rs is not None and rs.not_before > now:
                self.waiting_reason[card.id] = (
                    f"다시 시도하기 전에 기다립니다({int(rs.not_before - now) + 1}초)"
                )
                continue
            lin = store.get_lineage(self.conn, card.lineage_id)
            if lin is None or lin.held:
                person.add(card.id)  # a held lineage moves only after the person unholds it
                continue
            if card.repo_id not in r2_gate:
                r2_gate[card.repo_id] = self.r2_gate_ko(card.repo_id)
            if r2_gate[card.repo_id] is not None:
                # A result nobody can check yet would wait anyway: no paid run before R2.
                self.waiting_reason[card.id] = r2_gate[card.repo_id]
                continue
            if card.spec.kind is CardKind.BUILD:
                # §12, §19.2: queued merges x merge time over the threshold: new build
                # attempts wait (a signal that their work would be thrown away, not a cap).
                if card.repo_id not in pressure:
                    pressure[card.repo_id] = self.merge_backpressure_ko(card.repo_id)
                why = pressure[card.repo_id]
                if why is not None:
                    self.waiting_reason[card.id] = why
                    continue
            if not pacer.may_start(card.id, now):
                self.waiting_reason[card.id] = RELEASE_WAIT_REASON
                continue
            sel = self._select(card, statuses, lin.strikes, now)
            if isinstance(sel, NoSelection):
                # §4.4: cards that waited on an exhausted limit start at a pace after it resets.
                pacer.wait(card.id, sel.earliest_reset)
                if self._needs_person(card, sel, statuses):
                    person.add(card.id)
                self.waiting_reason[card.id] = "쓸 수 있는 offering이 없습니다: " + "; ".join(
                    sel.reasons_ko[:3]
                )
                continue
            peak = admission.prior_peak(sel.offering.harness, card.spec.kind)
            dec = self.places.admit(now, self.reservations(), peak)
            if not dec.admit:
                self.waiting_reason[card.id] = "입장 심사: " + "; ".join(dec.reasons_ko[:3])
                self._note_admission_block(dec.reasons_ko)
                if _disk_short(dec):
                    self.sweep_kept_worktrees(all_finished=True)  # disk-floor reclaim
                    self.disk_floor_reclaim()
                break  # one place in P1a: nothing else can start this tick
            self._last_admission_block = ()
            if self._start_attempt(card, sel, peak, now):
                pacer.started(card.id)
                busy_lineages.add(card.lineage_id)
                busy_paths.append(card.spec.owns_paths)
            elif self.waiting_reason.get(card.id) == REPO_LOCKED_REASON:
                locked_repos.add(card.repo_id)

    def _note_admission_block(self, reasons: tuple[str, ...]) -> None:
        # Compared without numbers: a load or a countdown that moves is the same block.
        key = tuple(_NUMBER_RE.sub("#", r) for r in reasons)
        if key == getattr(self, "_last_admission_block", ()):
            return
        self._last_admission_block = key
        with self.conn:
            self.emit(
                events.Kind.ADMISSION_BLOCKED,
                events.Level.INFO,
                subjects={"host": MAC_PLACE},
                payload={"reasons": list(reasons)[:5]},
            )

    def _select(
        self, card: Card, statuses: dict[str, OfferingStatus], strikes: int, now: float
    ) -> Selection | NoSelection:
        role = KIND_ROLE[card.spec.kind]
        offerings = self.config.routes.get(role, ()) if self.config is not None else ()
        rs = self._retry_states().get(card.id)
        # §5 policy_block: a vendor that refused the content is never asked again.
        hard = {o.id for o in offerings if rs is not None and o.model_vendor in rs.blocked_vendors}
        # DN-24: no judge of another model is left on for it: its output could not merge.
        lacking = set(self.no_cross_verifier(statuses)) & {o.id for o in offerings}
        hard |= lacking
        avoid = set(rs.avoid) if rs is not None else set()
        author = set(self._author_of_tests(card))
        kw = dict(now=now, size=card.spec.size_planned, prior_failures=strikes, login_busy=self.login_busy())
        # P1a-DEFAULT: §3.1 "다른 회사 모델 우선" and §5 "다른 runner나 offering" are
        # preferences, dropped in that order (the infra one first) when nothing else is left.
        sel: Selection | NoSelection | None = None
        tried: list[set[str]] = []
        for exclude in (hard | avoid | author, hard | author, hard | avoid, hard):
            if exclude in tried:
                continue
            tried.append(exclude)
            sel = router.select(role, offerings, statuses, self.bundles, exclude_ids=sorted(exclude), **kw)
            if isinstance(sel, Selection) or sel.login_wait:
                return sel  # DN-20: a taken login home delays the pick, it drops no preference
        assert sel is not None
        if lacking:
            why = f"교차 판정자 없음(다른 모델 판정자가 모두 꺼짐): {', '.join(sorted(lacking))}"
            sel = dataclasses.replace(sel, reasons_ko=(why, *sel.reasons_ko))
        return sel

    def _author_of_tests(self, card: Card) -> tuple[str, ...]:
        """§3.1/§4.3: a build card is not built by the offering that wrote its acceptance tests."""
        if card.spec.kind is not CardKind.BUILD or card.spec.acceptance is None:
            return ()
        att = last_success(self.conn, card.spec.acceptance.card)
        return (att.offering_id,) if att is not None else ()

    def _resume_seed(self, card: Card, canonical: Canonical, start_tree: str) -> str | None:
        """The stopped attempt's snapshot to start from (§11.2), under the repo lock.
        P1a-DEFAULT: only when the new start tree is the one that snapshot was taken
        from; once main moved, the worker starts from main and the handoff names the
        old snapshot (no automatic merge of the two)."""
        seed = store.kv_get(self.conn, kv_resume(card.id))
        if not isinstance(seed, dict) or seed.get("start_tree") != start_tree or not seed.get("tree"):
            return None
        try:
            return canonical.tree_of(str(seed["tree"]))
        except Exception:  # the snapshot is gone (gc, a removed wip ref)
            return None

    def _seed_without_denied(
        self, canonical: Canonical, card: Card, start_tree: str, seed_tree: str, globs: Sequence[str]
    ) -> tuple[str, list[str]]:
        """DN-33: the resume seed with every path of ``globs`` (the attempt's write-deny
        globs) put back as the start tree has it, and those paths. A seed may carry such a
        change (an agy attempt, which gets no deny rules; a restart seed; one stored before
        DN-33): the post-run checks diff from the start tree, so it fails them whatever the
        worker does, and a claude worker's deny rules refuse undoing it (its .git holds only
        the seed). Every such glob is a rule those checks enforce, so nothing they would
        accept is reset. Git trouble keeps the seed as it is (the checks decide)."""
        try:
            seed = canonical.ls_tree(seed_tree)
            start = canonical.ls_tree(start_tree)
            reset = sorted(
                p
                for p in seed.keys() | start.keys()
                if seed.get(p) != start.get(p) and protected.matches_any(p, globs)
            )
            if not reset:
                return seed_tree, []
            entries = dict(seed)
            for p in reset:
                if p in start:
                    entries[p] = start[p]
                else:
                    entries.pop(p, None)
            return canonical.write_tree(entries), reset
        except Exception as e:
            self._log(f"resume seed of {card.id} not cleared of write-denied paths: {e!r}")
            return seed_tree, []

    def _unreachable_criteria(
        self, canonical: Canonical, card: Card, start_tree: str, keep: Sequence[str]
    ) -> list[str]:
        """``pipeline.unreachable_criterion_paths`` on the start tree; [] when it cannot tell."""
        try:
            collect = pipeline.pytest_collect(canonical, start_tree, criteria=card.spec.done_criteria)
            return pipeline.unreachable_criterion_paths(
                canonical, card, tree=start_tree, keep=keep, test_globs=collect.globs
            )
        except Exception as e:  # git trouble: the check after the run decides
            self._log(f"criterion paths of {card.id} not checked before start: {e!r}")
            return []

    def _unbuildable_imports(
        self, canonical: Canonical, card: Card, start_tree: str, acc_paths: Sequence[str]
    ) -> list[tuple[str, str]]:
        """``acceptance.missing_package_modules`` on the build card's pinned Python files
        (DN-18 pre-filter); [] when git cannot tell (the checks after the run decide)."""
        try:
            entries = canonical.ls_tree(start_tree)
            py = [p for p in sorted(entries) if p.endswith(".py") and gitops.matches_any(p, acc_paths)]
            sources = {}
            for p in py[:IMPORT_SCAN_FILES_MAX]:
                blob = canonical.blob_text(entries[p].oid)
                if not blob.binary and not blob.truncated:
                    sources[p] = blob.text
            repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
            provided = cards_mod.provided_paths(card.spec, repo_cards)
            return acceptance.missing_package_modules(sources, entries, provided)
        except Exception as e:
            self._log(f"acceptance imports of {card.id} not checked before start: {e!r}")
            return []

    def _base_tree_problems(self, canonical: Canonical, card: Card, start_tree: str) -> list[str]:
        """``cards.base_tree_problems`` on the start tree (DN-14); [] when there is nothing
        to look at or git cannot tell (the checks after the run stay the backstop)."""
        spec = card.spec
        if not spec.context_files and not any(protected.is_stdlib_module(g) for g in spec.owns_paths):
            return []
        try:
            paths = canonical.ls_tree(start_tree)
        except Exception as e:
            self._log(f"start tree of {card.id} not read for DN-14: {e!r}")
            return []
        return cards_mod.base_tree_problems(spec, paths)

    def _start_attempt(self, card: Card, sel: Selection, peak: int, now: float) -> bool:
        place = cards_mod.placement_problem(card.spec)
        if place is not None:
            # DN-05 (§6.1): a card stored before intake refused these needs an R2 worker,
            # which comes with P1c; it never starts on the Mac R1.
            self.hold_one(card, place, level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM)
            return False
        goal = store.get_goal(self.conn, card.goal_id)
        canonical = self.canonical(card.repo_id)
        pins: list[acceptance.Pin] = []
        if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
            tcard = store.get_card(self.conn, card.spec.acceptance.card)
            repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
            try:
                pin = load_card_pin(canonical, tcard, repo_cards) if tcard is not None else None
            except PinError as e:
                self.hold_one(
                    card,
                    f"고정된 수락 테스트가 기록과 다릅니다: {e}",
                    level=events.Level.HIGH,
                    kind=HoldKind.INFRA,
                )
                return False
            if pin is None:
                self.waiting_reason[card.id] = "수락 테스트가 아직 고정되지 않았습니다"
                return False
            # §3.1: a test card may serve several build cards (AP(T)); the worker starts
            # with only its own acceptance tests, as its merge candidate will carry them.
            assert tcard is not None  # a pin comes from its test card
            pins.append(build_card_pin(pin, card, tcard, repo_cards))
        try:
            with canonical.lock(timeout=START_LOCK_TIMEOUT_S):
                base = canonical.rev_parse(MAIN_REF)
                if pins:
                    start_tree = acceptance.build_start_tree(
                        canonical, base_commit=base, pins=pins, lock_held=True
                    )
                else:
                    start_tree = canonical.tree_of(base)
                seed_tree = self._resume_seed(card, canonical, start_tree)
        except RepoLockTimeout:
            self.waiting_reason[card.id] = REPO_LOCKED_REASON
            return False
        if pins:
            missing = self._unreachable_criteria(canonical, card, start_tree, pins[0].paths)
            if missing:
                # S15: no build attempt can supply these test files (nonexec test_added), so
                # the card is held before a paid run; the check after a run stays the backstop.
                why = f"{pipeline.CRITERION_TEST_PATH_KO}: {', '.join(missing[:5])}"
                self.hold_one(card, why, level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM)
                return False
            unbuildable = self._unbuildable_imports(canonical, card, start_tree, pins[0].paths)
            if unbuildable:
                # DN-18: the pinned tests import a module of a package main has that this
                # card may not make (outside its owns and its dependencies'): held before a
                # paid run, as no build can turn those tests green.
                names = ", ".join(f"{m} ({f})" for f, m in unbuildable[:5])
                self.hold_one(
                    card,
                    f"{UNBUILDABLE_IMPORT_KO}: {names}",
                    level=events.Level.HIGH,
                    kind=HoldKind.CARD_PROBLEM,
                )
                return False
        base_problems = self._base_tree_problems(canonical, card, start_tree)
        if base_problems:
            # DN-14: what intake checked on main, again on the start tree before a paid run.
            self.hold_one(card, "; ".join(base_problems), level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM)
            return False
        ignored = self._owns_ignored(canonical, card, start_tree)
        if ignored:
            # DN-22: nothing the worker writes there would be collected; held before a paid run.
            why = f"{OWNS_IGNORED_KO}: {', '.join(ignored[:5])}"
            self.hold_one(card, why, level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM)
            return False
        e2e_after_build = False
        if card.spec.end_to_end:
            # Read before the attempt row exists. Only the prompt's hint depends on it: the
            # checks work out the red base again themselves (_dispatch_check).
            try:
                e2e_after_build = goal_pre_build_base(self.conn, canonical, card, base) is not None
            except Exception as e:
                self._log(f"pre-build base of {card.id} not read for its prompt: {e!r}")
        role = KIND_ROLE[card.spec.kind]
        with self.conn:
            aid = store.next_id(self.conn, ids.Kind.ATTEMPT)
            store.insert_attempt(
                self.conn,
                AttemptRecord(
                    id=aid,
                    card_id=card.id,
                    lineage_id=card.lineage_id,
                    role=role,
                    offering_id=sel.offering.id,
                    host_id=MAC_PLACE,
                    base_sha=base,
                    start_tree=start_tree,
                    started_at=now,
                ),
            )
            store.set_card_state(self.conn, card.id, CardState.RUNNING, expect=CardState.READY, now=now)
            # The resume seed stays until an attempt has a final snapshot of its own
            # (_on_attempt_done): a setup failure or a stop before spawn keeps it.
            self.emit(
                events.Kind.ATTEMPT_STARTED,
                events.Level.INFO,
                subjects=self.card_subjects(card, attempt=aid, offering=sel.offering.id, host=MAC_PLACE),
                payload={"role": role.value, "effort": sel.effort, "step": sel.step},
            )
        # DN-03: what the snapshots' path rules need, as the check after the run reads it.
        acc_paths, _ = goal_acceptance(store.list_cards(self.conn, goal_id=card.goal_id))
        full_test = criterion_from_json(store.kv_get(self.conn, kv_full_test(card.repo_id)))
        running_card = dataclasses.replace(card, state=CardState.RUNNING)
        scope = _ScopeRules(canonical, running_card, start_tree, acc_paths, full_test)
        # DN-33: the start tree's pytest config, read here with the other start-tree reads
        # so the worker thread goes straight to its run; the worker's deny rules need it.
        collect = scope.collect(self._log)
        seed_reset: list[str] = []
        if seed_tree is not None:
            deny = write_deny_globs(
                card.spec.kind,
                acceptance_paths=acc_paths,
                test_globs=collect.test_globs if collect is not None else (),
                test_roots=collect.test_roots if collect is not None else None,
            )
            seed_tree, seed_reset = self._seed_without_denied(canonical, card, start_tree, seed_tree, deny)
        placement: list[str] = []
        if card.spec.kind is CardKind.TEST and not card.spec.end_to_end:
            placement = placement_rules(card, store.list_cards(self.conn, repo_id=card.repo_id))
        elif card.spec.end_to_end and e2e_after_build:
            placement = [E2E_RED_BASE_KO]
        prompt = handoff.render_worker_prompt(
            goal,
            card,
            acceptance=card.spec.acceptance if card.spec.kind is CardKind.BUILD else None,
            handoff=store.kv_get(self.conn, kv_handoff(card.id)),
            decisions=placement,
            seeded=seed_tree is not None,
            seed_reset=seed_reset,
        )
        from orch.manager.core import RunningAttempt

        ra = RunningAttempt(
            attempt_id=aid,
            card_id=card.id,
            lineage_id=card.lineage_id,
            repo_id=card.repo_id,
            offering=sel.offering,
            place=MAC_PLACE,
            started_at=now,
            peak=peak,
            login_home=self.pick_login_home(sel.offering.harness),
        )
        self.running[aid] = ra
        self.places.mac.gate.record_admit(aid, now)
        self.waiting_reason.pop(card.id, None)
        timeout_s = self.attempt_timeout_s or card.spec.timeout_min * 60.0
        policy = self.config.policy if self.config is not None else None
        inputs = {
            "card": running_card,
            "goal": goal,
            "base": base,
            "start_tree": start_tree,
            "seed_tree": seed_tree,
            "prompt": prompt,
            "effort": sel.effort,
            "timeout_s": float(timeout_s),
            "credits": bool(policy and policy.credits.allow_google_ai_credits),
            "acceptance_paths": acc_paths,
            "full_test": full_test,
            # DN-12: §4.4 rule 9 counts this card's earlier agy 429 endings with quota left.
            "agy_429_prior": store.agy_429_quota_left_count(self.conn, card.id),
            # Handed to the worker thread, which alone uses it from here on.
            "scope": scope,
        }
        self.spawn(f"attempt-{aid}", self._attempt_job, ra, inputs, canonical)
        return True

    def _owns_ignored(self, canonical: Canonical, card: Card, start_tree: str) -> list[str]:
        """DN-22: the card's ``owns_paths`` when a snapshot could collect a file under none
        of them (each is wholly ignored, ``Canonical.wholly_ignored``); [] otherwise, and
        when git cannot tell (the run's 'no change' result stays the backstop)."""
        owns = tuple(card.spec.owns_paths)
        if not owns:
            return []
        try:
            ignored = canonical.wholly_ignored(start_tree, owns)
        except Exception as e:
            self._log(f"owns_paths of {card.id} not checked against .gitignore: {e!r}")
            return []
        return ignored if set(ignored) == set(owns) else []

    # ------------------------------------------------------------------ worker thread

    def _attempt_job(self, ra: Any, inp: dict[str, Any], canonical: Canonical) -> None:
        """Worker thread: credential, pinned exe, ``run_attempt``. Never touches the DB."""
        try:
            harness = ra.offering.harness
            adapter = self.adapters[harness]
            try:
                exe = self.exe_for(harness)
            except Exception as e:  # detection failed: the harness, not this card (§4.7, §5)
                raise HarnessUnavailable.from_error(harness, e) from e
            credential = creds.credential_for(ra.offering, self.credential_source)
            scope: _ScopeRules = inp["scope"]
            # DN-33: the post-run path rules as deny rules for the worker's file tools. A
            # pytest config the main thread could not read is asked once more here; still
            # unread, it leaves out only the rules that depend on it.
            collect = scope.collect(self._log)
            plan = AttemptPlan(
                attempt_id=ra.attempt_id,
                card=inp["card"],
                goal=inp["goal"],
                offering=ra.offering,
                effort=inp["effort"],
                exe=exe,
                base_commit=inp["base"],
                start_tree=inp["start_tree"],
                seed_tree=inp.get("seed_tree"),
                timeout_s=inp["timeout_s"],
                prompt=inp["prompt"],
                credential=credential,
                source_env=self.source_env,
                allow_google_ai_credits=inp["credits"],
                prior_content_blocks=int(inp.get("agy_429_prior") or 0),
                login_home=getattr(ra, "login_home", None),
                acceptance_paths=tuple(inp.get("acceptance_paths", ())),
                test_globs=collect.test_globs if collect is not None else (),
                test_roots=collect.test_roots if collect is not None else None,
            )
            seen_init: list[bool] = []

            def on_event(ev: Any) -> None:
                if not seen_init and isinstance(ev, Init):
                    seen_init.append(True)
                    self.post(lambda: self._on_attempt_init(ra))

            def on_spawn(info: SpawnInfo) -> None:
                self.post(lambda: self._on_attempt_spawn(ra, info))

            def on_snapshot(snap: Any) -> None:
                # DN-03, collector thread: git reads here, the DB write on the main thread.
                pairs = scope.violations(snap.tree, self._log)
                if pairs is not None:
                    capped, total = cap_scope_pairs(pairs)
                    self.post(lambda: self._on_attempt_scope(ra, snap.tree, capped, total))

            result = run_attempt(
                plan,
                canonical=canonical,
                paths=self.paths,
                adapter=adapter,
                on_spawn=on_spawn,
                on_snapshot=on_snapshot,
                on_event=on_event,
                stop_event=ra.stop,
                shed_flag=ra.shed_flag,
                pressure_fraction_fn=ra.pressure_fraction,
                manager_pid=self.manager_pid,
                agy_usage=self.agy_usage_in(getattr(ra, "login_home", None)) if harness == "agy" else None,
                **self.attempt_kwargs,
            )
        except Exception as e:
            err = e
            self.post(lambda: self._on_attempt_done(ra, None, err))
            return
        cls = result.classification
        # Probation of an auto-promoted CLI version (owner decision 3): a stopped run
        # says nothing about the CLI.
        drift = Outcome.HARNESS_DRIFT in (result.outcome, cls.outcome if cls is not None else None)
        why = cls.reason if cls is not None and cls.outcome is Outcome.HARNESS_DRIFT else result.reason
        why = why or ""
        rollback = self.note_cli_run(
            harness,
            exe,
            launched=bool(result.spawned),
            stopped=ra.stop.is_set() or result.stop_reason is StopReason.EXTERNAL,
            drift=drift,
            reason=f"harness_drift: {strip_controls(why)[:160]}" if why else "harness_drift",
            codes=tuple(getattr(cls, "drift_codes", ()) or ()),
            card=ra.card_id,
            upgrade=bool(getattr(cls, "cli_upgrade", False)),
        )
        final = result.result_tree
        pairs = scope.violations(final, self._log) if final is not None else None
        if final is not None and pairs is not None:
            # DN-03: the final snapshot's facts land before the done path reads them.
            capped, total = cap_scope_pairs(pairs)
            self.post(lambda: self._on_attempt_scope(ra, final, capped, total))
        self.post(lambda: self._on_attempt_done(ra, result, None))
        if rollback is not None:
            self.post(lambda: self.on_cli_rollback(rollback, run_id=ra.attempt_id))

    # ------------------------------------------------------------------ results (main thread)

    def _on_attempt_spawn(self, ra: Any, info: SpawnInfo) -> None:
        ra.pgid = info.pgid
        with self.conn:
            store.set_attempt_pgid(self.conn, ra.attempt_id, info.pgid)

    def _on_attempt_init(self, ra: Any) -> None:
        # P1a-DEFAULT: "stable" (§17.3 gate) = the CLI started and passed its init check.
        self.places.mac.gate.record_stable(ra.attempt_id, self.now())

    def _on_attempt_scope(
        self, ra: Any, tree: str, pairs: tuple[tuple[str, str], ...], total: int | None = None
    ) -> None:
        """DN-03: a snapshot's scope facts (§8.1 item 1 path rules) stored on the attempt;
        one HIGH ``scope_violation`` per (rule, path) new in this attempt. P1a only
        records and reports it: nothing stops the attempt (the P1b commander reads it).
        ``pairs`` come cut to ``store.SCOPE_FACTS_MAX`` (``cap_scope_pairs``)."""
        card = store.get_card(self.conn, ra.card_id)
        if card is None or store.get_attempt(self.conn, ra.attempt_id) is None:
            return
        with self.conn:
            new = store.update_scope_facts(
                self.conn, ra.attempt_id, tree=tree, violations=pairs, total=total, now=self.now()
            )
            for i, (rule, path) in enumerate(new[:SCOPE_EVENTS_MAX]):
                payload: dict[str, Any] = {"rule": rule, "path": strip_controls(path)[:300]}
                if i == SCOPE_EVENTS_MAX - 1 and len(new) > SCOPE_EVENTS_MAX:
                    payload["more"] = len(new) - SCOPE_EVENTS_MAX
                self.emit(
                    events.Kind.SCOPE_VIOLATION,
                    events.Level.HIGH,
                    subjects=self.card_subjects(card, attempt=ra.attempt_id, offering=ra.offering.id),
                    payload=payload,
                )

    def _attempt_facts(self, card_id: str, attempt_id: str) -> dict[str, Any]:
        """Manager facts of one attempt for its handoff (§10): the path rules broken at its
        last snapshot (DN-03) and the files its final snapshot left out (DN-22)."""
        out: dict[str, Any] = {}
        facts = store.get_scope_facts(self.conn, attempt_id)
        if facts is not None and facts.violations:
            out[handoff.HANDOFF_SCOPE_VIOLATIONS] = [list(p) for p in facts.violations[:50]]
        unc = store.kv_get(self.conn, kv_uncollected(card_id))
        if isinstance(unc, dict) and unc.get("attempt") == attempt_id:
            out[handoff.HANDOFF_UNCOLLECTED] = {k: unc.get(k) for k in ("paths", "more", "bytes")}
        return out

    def _on_attempt_done(self, ra: Any, result: Any, err: BaseException | None) -> None:
        self.running.pop(ra.attempt_id, None)
        self.places.mac.gate.record_ended(ra.attempt_id)
        card = store.get_card(self.conn, ra.card_id)
        if card is None:
            return
        if err is not None:
            self._attempt_setup_failed(ra, card, err)
            return
        self.keychain_answered(ra.offering)  # run_attempt got its credential
        from orch.manager.core import CANCEL, SHED, SHUTDOWN, STOP_ALL, STOP_CARD

        outcome: Outcome = result.outcome
        reason: str = result.reason or ""
        counts: bool = bool(result.counts_as_failure)
        kind = ra.stop_kind
        stopped = kind is not None and (
            result.stop_reason is StopReason.EXTERNAL
            or not result.spawned
            or outcome in (Outcome.SUPERSEDED, Outcome.RESOURCE_PRESSURE)
        )
        if stopped:
            outcome = Outcome.RESOURCE_PRESSURE if kind == SHED else Outcome.SUPERSEDED
            counts = False
            reason = {
                SHED: "메모리 압박으로 덜어냄(실패로 세지 않음)",
                STOP_ALL: "사람이 멈춤",
                STOP_CARD: "사람이 카드를 멈춤",
                CANCEL: "목표 취소",
                SHUTDOWN: SHUTDOWN_REASON,
            }.get(kind, "사람이 offering을 멈춤")
        leak = bool(result.leak_findings)
        blocked = outcome is Outcome.SUCCEEDED and result.worker_status == STATUS_BLOCKED
        # P1a-DEFAULT: a worker that says "done" but changed nothing failed its task (counted).
        # A result without a final snapshot has an unknown change set, never "no change".
        if (
            not stopped
            and not leak
            and outcome is Outcome.SUCCEEDED
            and not blocked
            and not result.changed
            and result.result_tree is not None
        ):
            outcome, reason, counts = Outcome.TASK_FAIL, NO_CHANGE_REASON, True
        elif (
            not stopped
            and not leak
            and outcome is Outcome.SUCCEEDED
            and not blocked
            and self._fix_unchanged(card, ra.attempt_id, result.result_tree)
        ):
            outcome, reason, counts = Outcome.TASK_FAIL, FIX_NO_CHANGE_REASON, True
        if leak:
            counts = False
        now = self.now()
        # DN-15 part 2: what the classification decided, committed before the card moves on
        # (a leaked result keeps neither its tree nor the worker's words).
        mark = store.AttemptEndMark(
            outcome=outcome,
            reason=reason[:500],
            counts_as_failure=counts,
            worker_status=result.worker_status,
            blocked_reason=result.blocked_reason,
            leaked=leak,
            result_tree=None if leak else result.result_tree,
            changed=bool(result.changed) and not leak,
            claims=None if leak or result.claims is None else result.claims.as_dict(),
            at=now,
        )
        with self.conn:
            store.set_attempt_end_mark(self.conn, ra.attempt_id, mark)
        usage = result.usage
        # Read before the transaction (a git call); a leaked result is never pointed at.
        head = None
        if card.state is CardState.RUNNING and not leak:
            head = self.wip_head(self.canonical(card.repo_id), ra.attempt_id)
        payload: dict[str, Any] = {
            "outcome": outcome.value,
            "reason": reason[:300],
            "counts": counts,
            "tool_calls": result.tool_calls,
        }
        kept = getattr(result, "kept_worktree", None)
        if kept is not None:
            payload["kept_worktree"] = str(kept)  # the work's only copy, removed later
        waste = shed_waste(usage) if stopped and kind == SHED else None
        if waste is not None:
            payload["shed_waste"] = waste  # §12, §17.5: what the shed attempt spent
        leftovers = getattr(result, "leak_signals", None)
        if leftovers is not None and leftovers.any:
            # Processes that outlived the attempt or held its pipe (§5 resource_leak candidates).
            payload["leftovers"] = {
                "killed": leftovers.leftovers_killed,
                "group_not_empty": leftovers.group_not_empty,
                "pipe_held": leftovers.pipe_leak,
            }
        # One transaction: the attempt's end and the card's next state commit together,
        # so a crash between them cannot leave the card RUNNING with no attempt (§2.1).
        with self.conn:
            store.finish_attempt(
                self.conn,
                ra.attempt_id,
                outcome=outcome,
                reason=reason[:500],
                result_tree=result.result_tree,
                counts_as_failure=counts,
                usage=usage,
                ended_at=now,
            )
            quota_left = getattr(result, "agy_quota_left", None)
            if quota_left is not None:  # DN-12: the agy 429 fact, for §4.4 rule 9
                store.set_attempt_agy_429(self.conn, ra.attempt_id, quota_left)
            if result.spawned and result.result_tree is not None and not leak:
                # §11.2 resume seed: used up once an attempt has a final snapshot of its
                # own (a stop below may save a newer one). A setup failure, a stop before
                # spawn or a lost snapshot keeps it for the next attempt.
                if store.kv_get(self.conn, kv_resume(card.id)) is not None:
                    store.kv_set(self.conn, kv_resume(card.id), None, now=now)
            self._note_uncollected(ra, card, None if leak else getattr(result, "uncollected", None), now)
            if usage is not None:
                store.ledger_append(
                    self.conn,
                    offering_id=ra.offering.id,
                    attempt_id=ra.attempt_id,
                    served_model=usage.served_model,
                    tokens_in=usage.tokens_in,
                    tokens_out=usage.tokens_out,
                    cache_read_tokens=usage.cache_read_tokens,
                    cache_write_tokens=usage.cache_write_tokens,
                    usd_est=usage.usd_est,
                    duration_s=result.duration_s,
                    ts=now,
                )
            if kept is not None:
                self._record_kept_worktree(ra.attempt_id, card.id)
            if waste is not None:
                add_shed_waste(self.conn, waste, now=now)
            self.emit(
                events.Kind.ATTEMPT_FINISHED,
                events.Level.WARN if counts or leak or "leftovers" in payload else events.Level.INFO,
                subjects=self.card_subjects(card, attempt=ra.attempt_id, offering=ra.offering.id),
                payload=payload,
            )
            if not stopped and result.classification is not None:
                self.apply_router_actions(
                    ra.offering,
                    result.classification,
                    result.cli_version,
                    started_at=ra.started_at,
                    run_id=ra.attempt_id,
                    login_home=getattr(ra, "login_home", None),
                )
                if result.spawned:
                    self._record_breaker(ra, card, result)
            if leak:
                self._on_leak(ra, card, result)
            if card.state is not CardState.RUNNING:
                return  # moved meanwhile (e.g. the goal was cancelled)
            self._after_attempt(ra, card, result, outcome, reason, counts, stopped, leak, blocked, head)

    def _fix_unchanged(self, card: Card, attempt_id: str, result_tree: str | None) -> bool:
        """DN-16: this attempt is the one conditional fix, started from the judged candidate
        (its ``kv_resume`` seed, written with the PASS_CONDITIONAL), and ends on that very
        tree. ``changed`` counts from the start tree, so it is not empty there."""
        seed = store.kv_get(self.conn, kv_resume(card.id))
        mark = store.kv_get(self.conn, kv_pc_streak(card.id))
        if not isinstance(seed, dict) or not isinstance(mark, dict) or not result_tree:
            return False
        if seed.get("attempt") != mark.get("attempt") or seed.get("tree") != result_tree:
            return False
        att = store.get_attempt(self.conn, attempt_id)
        return att is not None and att.start_tree == seed.get("start_tree")

    def _after_attempt(
        self,
        ra: Any,
        card: Card,
        result: Any,
        outcome: Outcome,
        reason: str,
        counts: bool,
        stopped: bool,
        leak: bool,
        blocked: bool,
        head: str | None,
    ) -> None:
        """The card's next state after its attempt ended (inside ``with conn``)."""
        from orch.manager.core import CANCEL

        usage = result.usage
        claims = None if leak else result.claims  # the worker's words may carry the secret
        if stopped:
            if ra.stop_kind != CANCEL:
                # §11.2 "스냅샷과 인계로 이어서": the next attempt hears that this one was
                # stopped and where its snapshot is, and its worktree starts from that
                # snapshot (see _resume_seed).
                if head is None:
                    # No snapshot of this attempt (stopped before spawn, or none taken):
                    # the earlier snapshot is still the work to continue from.
                    prev = store.kv_get(self.conn, kv_handoff(card.id))
                    head = prev.get("head_sha") if isinstance(prev, dict) else None
                self.save_handoff(
                    card,
                    head_sha=head,
                    claims=claims,
                    usage=usage,
                    outcome=outcome.value,
                    reason=reason,
                    extra={**self._carry_handoff(card), **self._attempt_facts(card.id, ra.attempt_id)},
                )
                att = store.get_attempt(self.conn, ra.attempt_id)
                if not leak and result.result_tree and result.changed and att is not None:
                    seed = {
                        "attempt": ra.attempt_id,
                        "start_tree": att.start_tree,
                        "tree": result.result_tree,
                    }
                    store.kv_set(self.conn, kv_resume(card.id), seed, now=self.now())
            target = self._stop_target(card, ra.stop_kind)
            self.set_card_state(card, target, expect=CardState.RUNNING, reason=reason)
            return
        if leak:
            # §6.4: the result is excluded. The next worker is told why; repeated drops
            # (a token-shaped string the task keeps showing) hold the card for a person.
            self.save_handoff(
                card,
                usage=usage,
                outcome=outcome.value,
                reason=LEAK_HANDOFF_REASON,
                extra=self._carry_handoff(card),
            )
            self.infra_retry(
                card, LEAK_RETRY_REASON, attempt_id=ra.attempt_id, backoff=False, hold_prefix=LEAK_HOLD_PREFIX
            )
            return
        if blocked and result.changed and result.result_tree is not None:
            # DN-17 (b), owner 2026-12-07: the change of a blocked attempt is checked first;
            # pass or fail, the card is then held with the check report and never judged
            # (CheckMixin._on_checks_done reads the end mark). Like a success, no reset_infra.
            self.set_card_state(card, CardState.CHECKING, expect=CardState.RUNNING, reason=reason)
            return
        if blocked:
            self.reset_infra(card.id)
            self.hold_one(
                card, f"blocked: {result.blocked_reason}", kind=HoldKind.BLOCKED, attempt=ra.attempt_id
            )
            return
        if outcome is Outcome.SUCCEEDED:
            # No reset_infra here: a finished worker says nothing about the R2 place, and
            # resetting would let a dead R2 place rerun paid workers forever (§5). The
            # checks reset the count once R2 answers.
            self.set_card_state(card, CardState.CHECKING, expect=CardState.RUNNING)
            return
        self.save_handoff(
            card,
            head_sha=head,
            claims=claims,
            usage=usage,
            outcome=outcome.value,
            reason=reason,
            extra=self._attempt_facts(card.id, ra.attempt_id),
        )
        if counts:
            self.reset_infra(card.id)
            self.strike(card, reason, attempt_id=ra.attempt_id)
        elif outcome is Outcome.POLICY_BLOCK:
            self._on_policy_block(ra, card, reason)
        elif outcome is Outcome.HARNESS_DRIFT and self._drifted_before(card.id, ra.attempt_id):
            # Review safety-1: harness_drift is not a strike, but a card that drifts again
            # waits like an infra retry (backoff, another offering first, held after
            # INFRA_HOLD_AFTER in a row), so one card cannot cycle through CLI copies.
            self.infra_retry(card, reason, attempt_id=ra.attempt_id, avoid_offering=ra.offering.id)
        elif outcome in router.INFRA_OUTCOMES:
            # §5 transient / timeout_infra: not counted, backoff, then another offering;
            # INFRA_HOLD_AFTER in a row hold the card. The offering is avoided only when
            # the provider or the CLI failed (not, e.g., a lost final snapshot).
            cls = result.classification
            failed_here = cls is None or cls.outcome in router.INFRA_OUTCOMES
            self.infra_retry(
                card, reason, attempt_id=ra.attempt_id, avoid_offering=ra.offering.id if failed_here else None
            )
        else:
            self.set_card_state(card, CardState.READY, expect=CardState.RUNNING, reason=reason)

    def _drifted_before(self, card_id: str, attempt_id: str) -> bool:
        """An earlier attempt of the card ended in harness_drift."""
        return any(
            a.id != attempt_id and a.outcome is Outcome.HARNESS_DRIFT
            for a in store.list_attempts_for_card(self.conn, card_id)
        )

    def _note_uncollected(self, ra: Any, card: Card, unc: gitops.Uncollected | None, now: float) -> None:
        """DN-22 (inside ``with conn``): files under owns_paths the final snapshot left out
        (ignored, nested repositories) are kept per card for the handoff
        (``_attempt_facts``) with one WARN event; an attempt without any clears them."""
        key = kv_uncollected(card.id)
        if unc is None or not unc.count:
            if store.kv_get(self.conn, key) is not None:
                store.kv_set(self.conn, key, None, now=now)
            return
        paths = [strip_controls(p)[:300] for p in unc.paths]
        rec = {"attempt": ra.attempt_id, "paths": paths, "more": unc.more, "bytes": unc.bytes}
        store.kv_set(self.conn, key, rec, now=now)
        self.emit(
            events.Kind.UNCOLLECTED_FILES,
            events.Level.WARN,
            subjects=self.card_subjects(card, attempt=ra.attempt_id),
            payload={"count": unc.count, "bytes": unc.bytes},
        )

    def _stop_target(self, card: Card, kind: str | None) -> CardState:
        """Where a stopped attempt's card goes. A person's stop keeps it STOPPED only
        while that stop is still in force, or still on its way to its record: a resume
        that came before the worker had exited already lifted it, and nothing else would
        wake the card."""
        from orch.manager.core import CANCEL, STOP_ALL, STOP_CARD

        if kind == CANCEL:
            return CardState.CANCELLED
        if kind in (STOP_ALL, STOP_CARD) and (
            self.full_stop()
            or self.stop_file_present()
            or self.card_stopped(card.id)
            or self.stop_waiting(kind, card.id)
        ):
            return CardState.STOPPED
        return CardState.READY

    def _on_policy_block(self, ra: Any, card: Card, reason: str) -> None:
        """§5 policy_block: the content is not sent to that vendor again; another
        vendor's offering takes the card, or a person decides when there is none."""
        vendor = ra.offering.model_vendor
        rs = self._retry_for(card.id)
        rs.blocked_vendors.add(vendor)
        self._persist_retry(card.id)  # kept across a restart (DN-07); a hold below clears it
        role = KIND_ROLE[card.spec.kind]
        offerings = self.config.routes.get(role, ()) if self.config is not None else ()
        if not any(o.model_vendor not in rs.blocked_vendors for o in offerings):
            self.hold_one(
                card,
                f"{POLICY_BLOCK_HOLD}: {reason}",
                level=events.Level.HIGH,
                kind=HoldKind.INFRA,
                attempt=ra.attempt_id,
            )
            return
        self.infra_retry(
            card, f"{POLICY_BLOCK_MOVED}({vendor}): {reason}", attempt_id=ra.attempt_id, backoff=False
        )

    def _attempt_setup_failed(self, ra: Any, card: Card, err: BaseException) -> None:
        """Credential, CLI detection or worktree setup failed: never the card's fault (§5)."""
        from orch.manager.core import CANCEL, STOP_ALL, STOP_CARD

        disable: list[str] = []
        avoid: str | None = None
        harness_off = isinstance(err, HarnessUnavailable) and not err.transient
        keychain = isinstance(err, creds.CredentialReadError)
        if isinstance(err, HarnessUnavailable) and err.transient:
            # A detection that may pass by itself: retry elsewhere, nothing turned off.
            reason = f"CLI 확인이 잠시 실패함: {strip_controls(err.detail)[:200]}"
            avoid = ra.offering.id
        elif isinstance(err, HarnessUnavailable):
            # §5 harness_drift-like: every offering of the harness goes off with the
            # reason; the router moves on. A person turns them back on after fixing the CLI.
            reason = harness_off_reason(err.detail)
        elif keychain:
            # The keychain did not answer this time (locked, a dialog): the offering
            # pauses and the card waits or moves on, without counting (see keychain_pause).
            reason = str(err)[:300] or "키체인을 읽지 못했습니다"
        elif isinstance(err, creds.CredentialError):
            reason = "자격증명을 읽지 못했습니다"
            disable = [ra.offering.id]
        elif isinstance(err, KeyError):
            reason = "이 하네스의 어댑터가 없습니다"
            disable = [ra.offering.id]
        elif isinstance(err, AttemptSetupError):
            reason = f"작업 준비 실패: {err}"[:300]
        else:
            reason = f"작업 시작 실패: {type(err).__name__}"
        offering_off = harness_off or keychain or bool(disable)
        self._log(f"attempt {ra.attempt_id} setup failed: {err!r}")
        payload: dict[str, Any] = {"outcome": Outcome.TRANSIENT.value, "reason": reason, "counts": False}
        # run_attempt raised after it made the worktree (a callback error): the worktree
        # was kept like after a failed final snapshot, so it is recorded the same way.
        kept = self.paths.worktree(ra.attempt_id)
        if kept.exists():
            payload["kept_worktree"] = str(kept)
        with self.conn:  # the attempt's end and the card's next state commit together
            store.finish_attempt(
                self.conn, ra.attempt_id, outcome=Outcome.TRANSIENT, reason=reason, ended_at=self.now()
            )
            if "kept_worktree" in payload:
                self._record_kept_worktree(ra.attempt_id, card.id)
            self.emit(
                events.Kind.ATTEMPT_FINISHED,
                events.Level.WARN,
                subjects=self.card_subjects(card, attempt=ra.attempt_id, offering=ra.offering.id),
                payload=payload,
            )
            if harness_off:
                assert isinstance(err, HarnessUnavailable)
                self.harness_offerings_off(err.harness, err.detail)
            if keychain:
                self.keychain_pause(ra.offering, reason)
            for oid in disable:
                store.disable_offering(self.conn, oid, reason, now=self.now())
                self.emit(
                    events.Kind.OFFERING_DISABLED,
                    events.Level.WARN,
                    subjects={"offering": oid},
                    payload={"reason": reason},
                )
            if card.state is not CardState.RUNNING:
                return
            if ra.stop_kind in (STOP_ALL, STOP_CARD, CANCEL):
                target = self._stop_target(card, ra.stop_kind)
                self.set_card_state(card, target, expect=CardState.RUNNING, reason=reason)
            elif offering_off:
                self.set_card_state(card, CardState.READY, expect=CardState.RUNNING, reason=reason)
            else:
                self.infra_retry(card, reason, attempt_id=ra.attempt_id, avoid_offering=avoid)

    def _record_kept_worktree(self, attempt_id: str, card_id: str) -> None:
        kept = store.kv_get(self.conn, KEPT_WORKTREES_KV) or {}
        kept = dict(kept) if isinstance(kept, dict) else {}
        kept[attempt_id] = {"card": card_id, "at": self.now()}
        store.kv_set(self.conn, KEPT_WORKTREES_KV, kept, now=self.now())

    def sweep_kept_worktrees(self, *, all_finished: bool = False) -> int:
        """Remove worktrees kept after a failed final snapshot once their card is merged
        or cancelled, or after KEPT_WORKTREE_TTL_S; ``all_finished`` removes every one
        (disk-floor reclaim). The path is rebuilt from the attempt id, never read from
        the DB. Returns how many entries were dropped."""
        kept = store.kv_get(self.conn, KEPT_WORKTREES_KV)
        if not isinstance(kept, dict) or not kept:
            return 0
        now = self.now()
        left: dict[str, Any] = {}
        for aid, rec in kept.items():
            if not ids.is_id(aid, ids.Kind.ATTEMPT):
                continue  # not an attempt id: nothing to remove, the entry goes
            rec = rec if isinstance(rec, dict) else {}
            card = store.get_card(self.conn, str(rec.get("card", "")))
            done = card is None or card.state in TERMINAL_CARD_STATES
            at = rec.get("at")
            old = not isinstance(at, (int, float)) or now - at >= KEPT_WORKTREE_TTL_S
            if aid in self.running or not (all_finished or done or old):
                left[aid] = rec
                continue
            err = remove_worktree(self.paths.worktree(aid))
            if err is not None:
                self._log(f"kept worktree of {aid} not removed: {err}")
                left[aid] = rec
        if len(left) != len(kept):
            with self.conn:
                store.kv_set(self.conn, KEPT_WORKTREES_KV, left, now=now)
        return len(kept) - len(left)

    def disk_floor_reclaim(self) -> bool:
        """§17.3 disk floor: "스냅샷 ref를 정리한다". On a worker thread, per repo under its
        lock: the worktrees and ``refs/orch/wip/<attempt>`` of MERGED or CANCELLED cards
        go, then ``Canonical.reclaim`` packs and prunes what nothing needs any more. Kept:
        every ref, the start and result trees of unfinished cards' attempts, their judge
        targets and resume snapshots, queued and committing merge candidates, and the
        judged heads of unfinished cards; reclaim's expiry spares objects written but not
        yet recorded. At most once per DISK_RECLAIM_EVERY_S. Returns True when started."""
        now = self.now()
        last = self.__dict__.get("_disk_reclaim_at")
        if self.__dict__.get("_disk_reclaim_running") or (
            last is not None and now - last < DISK_RECLAIM_EVERY_S
        ):
            return False
        finished = (CardState.MERGED, CardState.CANCELLED)
        plans: list[tuple[str, Canonical, list[str], list[str]]] = []
        for repo in store.list_repos(self.conn):
            drop: list[str] = []
            keep: list[str] = []
            for c in store.list_cards(self.conn, repo_id=repo.id):
                atts = store.list_attempts_for_card(self.conn, c.id)
                if c.state in finished:
                    drop += [a.id for a in atts if a.id not in self.running]
                    continue
                for a in atts:
                    keep += [t for t in (a.start_tree, a.result_tree) if t]
                for key in (kv_judge_target(c.id), kv_resume(c.id)):
                    rec = store.kv_get(self.conn, key)
                    if isinstance(rec, dict):
                        keep += [
                            str(rec[k]) for k in ("tree", "from_tree", "head", "start_tree") if rec.get(k)
                        ]
                keep += [
                    r["head_sha"]
                    for r in self.conn.execute("SELECT head_sha FROM verdicts WHERE card_id = ?", (c.id,))
                ]
            for m in (
                *store.list_queued_merges(self.conn, repo.id),
                *store.get_committing(self.conn, repo.id),
            ):
                keep += [x for x in (m.candidate_sha, m.expected_old_sha) if x]
            keep = [k for k in dict.fromkeys(keep) if _OID_RE.fullmatch(k)]
            try:
                canonical = self.canonical(repo.id)
            except Exception as e:  # a repo that cannot be opened is left alone
                self._log(f"disk reclaim skips {repo.id}: {e!r}")
                continue
            plans.append((repo.id, canonical, drop, keep))
        self._disk_reclaim_at = now
        self._disk_reclaim_running = True
        self.spawn("disk-reclaim", self._disk_reclaim_job, plans)
        return True

    def _disk_reclaim_job(self, plans: list[tuple[str, Canonical, list[str], list[str]]]) -> None:
        """Worker thread: never touches the DB."""
        done: list[tuple[str, int, int, str | None]] = []
        try:
            for repo_id, canonical, drop, keep in plans:
                removed = 0
                for aid in drop:
                    wt = self.paths.worktree(aid)
                    if wt.exists() and remove_worktree(wt) is None:
                        removed += 1
                try:
                    with canonical.lock():
                        refs = canonical.drop_wip_refs(drop)
                        canonical.reclaim(keep=keep)
                    done.append((repo_id, refs, removed, None))
                except Exception as e:  # tried again on the next refusal
                    done.append((repo_id, 0, removed, f"{type(e).__name__}: {e}"[:300]))
        finally:
            self.post(lambda: self._on_disk_reclaim(done))

    def _on_disk_reclaim(self, done: list[tuple[str, int, int, str | None]]) -> None:
        self._disk_reclaim_running = False
        with self.conn:
            for repo_id, refs, removed, err in done:
                if err is not None:
                    self._log(f"disk reclaim of {repo_id} failed: {err}")
                self.emit(
                    events.Kind.ADMISSION_BLOCKED,
                    events.Level.WARN if err else events.Level.INFO,
                    subjects={"repo": repo_id, "host": MAC_PLACE},
                    payload={
                        "reclaim": {"wip_refs": refs, "worktrees": removed, "error": err},
                        "reasons": ["디스크 여유가 바닥 아래라 끝난 작업의 스냅샷을 정리했습니다"],
                    },
                )

    def harness_offerings_off(self, harness: str, detail: str) -> str:
        """Turn off every enabled offering of ``harness``: its CLI failed detection (§4.7),
        so no offering of it can run until a CLI is pinned (the CLI on PATH is looked at
        now, then every ``CLI_STOPPED_RECHECK_S``) or a person turns them on. Returns the
        reason. For the judge path too (a judge's ``exe_for`` failure)."""
        reason = harness_off_reason(detail)
        request = getattr(self, "request_cli_follow", None)
        if request is not None:
            request()  # review behaviour-5: the follow-up then rechecks every 10 minutes
        with self.conn:
            for st in store.list_offerings(self.conn):
                if st.offering.harness != harness or st.disabled:
                    continue
                store.disable_offering(self.conn, st.offering.id, reason, now=self.now())
                self.emit(
                    events.Kind.OFFERING_DISABLED,
                    events.Level.WARN,
                    subjects={"offering": st.offering.id},
                    payload={"reason": reason},
                )
        return reason

    def _on_leak(self, ra: Any, card: Card, result: Any) -> None:
        """§6.4: the result is excluded; a leaked registered credential turns the offering off."""
        registered = any(f.registered for f in result.leak_findings)
        self.emit(
            events.Kind.LEAK_DETECTED,
            events.Level.HIGH,
            subjects=self.card_subjects(card, attempt=ra.attempt_id, offering=ra.offering.id),
            payload={
                "findings": [{"kind": f.kind, "location": f.location} for f in result.leak_findings[:10]],
                "registered": registered,
            },
        )
        if registered:
            store.disable_offering(self.conn, ra.offering.id, LEAK_DISABLED_REASON, now=self.now())
            self.emit(
                events.Kind.OFFERING_DISABLED,
                events.Level.HIGH,
                subjects={"offering": ra.offering.id},
                payload={"reason": LEAK_DISABLED_REASON},
            )


def shed_waste(usage: Any) -> dict[str, Any]:
    """What one shed attempt spent: its tokens (input, output and cache) and estimate."""
    if usage is None:
        return {"tokens": 0, "usd_est": None}
    tokens = sum(
        int(getattr(usage, k, 0) or 0)
        for k in ("tokens_in", "tokens_out", "cache_read_tokens", "cache_write_tokens")
    )
    usd = getattr(usage, "usd_est", None)
    return {"tokens": tokens, "usd_est": float(usd) if isinstance(usd, (int, float)) else None}


def add_shed_waste(conn: Any, waste: Mapping[str, Any], *, now: float) -> None:
    """Add one shed attempt to the running total that `orch top` shows (inside ``with conn``).
    P1a-DEFAULT: a total since the manager home was made, like the merged count."""
    total = store.kv_get(conn, SHED_WASTE_KV)
    total = dict(total) if isinstance(total, dict) else {}
    usd = waste.get("usd_est")
    store.kv_set(
        conn,
        SHED_WASTE_KV,
        {
            "attempts": int(total.get("attempts") or 0) + 1,
            "tokens": int(total.get("tokens") or 0) + int(waste.get("tokens") or 0),
            "usd_est": float(total.get("usd_est") or 0.0) + (float(usd) if usd is not None else 0.0),
        },
        now=now,
    )


def build_card_pin(
    full: acceptance.Pin, card: Card, test_card: Card, repo_cards: Sequence[Card]
) -> acceptance.Pin:
    """The part of ``test_card``'s pin that goes with build card ``card`` (§3.1): its
    start tree, its checks, its merge candidate and the recheck all use this one.

    ``card``'s own acceptance paths, plus the pinned files under the test card's own
    ``acceptance.paths`` that lie under no other build card's paths and are not test
    files by name (``runs_as_test``): shared case data and helper modules its tests
    read. Each build carries them and the first to merge brings them to main.
    Another build card's tests (a cancelled one's too: its red tests stay pinned)
    never ride along (R0), and neither does a test no build card's criteria run
    (T2/T4, §14: no red acceptance test on main without its build). What does ride
    along and fails in the build's full test holds the build as a card problem
    (``pipeline.PINNED_TEST_RED_KO``, U0/U1). A test-card glob
    with only such data is carried whole; otherwise its files are carried in parts
    (T10: a broad glob that also covers the build cards' paths, ``_helper_globs``).
    """
    assert card.spec.acceptance is not None
    own = tuple(card.spec.acceptance.paths)
    others = [
        g
        for b in repo_cards
        if b.id != card.id
        and b.spec.kind is CardKind.BUILD
        and b.spec.acceptance is not None
        and b.spec.acceptance.card == test_card.id
        for g in b.spec.acceptance.paths
    ]
    mine = test_card.spec.acceptance.paths if test_card.spec.acceptance is not None else ()
    extra: list[str] = []
    for g in mine:
        if g not in full.paths or g in own:
            continue
        under = sorted(
            f for f in full.file_hashes if gitops.path_matches(f, g) and not gitops.matches_any(f, own)
        )
        if not any(protected.globs_may_overlap(g, o) for o in others) and not any(map(runs_as_test, under)):
            extra.append(g)
            continue
        extra += _helper_globs(g, under, others)
    return acceptance.narrow(full, (*own, *dict.fromkeys(extra)))


def placement_rules(test_card: Card, repo_cards: Sequence[Card]) -> list[str]:
    """Where a non-e2e test card's worker puts each test (T2/T4), given as constraints
    in its prompt: a build card carries only its own acceptance paths and the non-test
    files of the test card's own paths (``build_card_pin``), so a test put anywhere
    else reaches no build and the build requiring it fails every attempt."""
    builds = build_cards_of(test_card, repo_cards)
    out: list[str] = []
    build_globs: list[str] = []
    for b in builds:
        acc = b.spec.acceptance
        assert acc is not None
        build_globs += acc.paths
        out.append(
            f"build 카드 {b.id}의 수락 테스트({', '.join(acc.test_ids)})는 그 카드의 수락 테스트 경로"
            f"({', '.join(acc.paths)}) 아래 파일에 쓴다. 그 build 카드에는 그 경로의 테스트만 실린다."
        )
    own = test_card.spec.acceptance.paths if test_card.spec.acceptance is not None else ()
    shared = [g for g in own if not any(protected.glob_covers(b, g) for b in build_globs)]
    if shared:
        out.append(
            f"이 카드 자신의 수락 테스트 경로({', '.join(shared)})에는 테스트가 읽는 데이터·도우미 "
            "파일만 둔다. 그곳의 테스트 파일(test_*.py 같은 이름)은 어느 build 카드에도 실리지 않으므로 "
            "도우미·데이터 파일에는 그런 이름을 쓰지 않는다."
        )
    if builds:
        out.append("여러 build 카드에 걸친 테스트는 이 카드에 쓰지 않는다. 종단 수락 카드가 쓴다.")
    return out


def _helper_globs(g: str, under: Sequence[str], others: Sequence[str]) -> list[str]:
    """The files of ``under`` (pinned, under test-card glob ``g``) a build carries: not
    test files by name and under no sibling build's glob, as few globs as possible.

    Each goes in as ``d/**`` for its highest directory ``d`` inside ``g`` that holds
    no left-out file and that no sibling glob reaches, else as its literal path
    (T10: one glob per file made each match O(files x globs)). P1a-DEFAULT: a name
    with a glob character (``*``, ``?``) goes in only within such a directory.
    """

    def kept(f: str) -> bool:
        return not runs_as_test(f) and not protected.matches_any(f, others, casefold=True)

    def parents(f: str) -> list[str]:
        parts = f.split("/")[:-1]
        return ["/".join(parts[: i + 1]) for i in range(len(parts))]

    blocked = {d for f in under if not kept(f) for d in parents(f)}
    whole: dict[str, bool] = {}

    def carried_whole(d: str) -> bool:
        if d not in whole:
            dg = d + "/**"
            whole[d] = (
                d not in blocked
                and "*" not in d
                and "?" not in d
                and protected.glob_covers(g, dg)
                and not any(protected.globs_may_overlap(dg, o) for o in others)
            )
        return whole[d]

    out: list[str] = []
    for f in under:
        if not kept(f):
            continue
        d = next((d for d in parents(f) if carried_whole(d)), None)
        if d is not None:
            out.append(d + "/**")
        elif "*" not in f and "?" not in f:
            out.append(f)
    return list(dict.fromkeys(out))


#: Start of the reason of an offering turned off because its CLI could not be used
#: (detection or pinning failed). A copy of that CLI pinned turns these back on (core).
HARNESS_OFF_KO = "CLI를 쓸 수 없어 껐습니다"
#: Start of the reason of an offering turned off because the vendor asked for a newer CLI
#: (§4.7, ``Classification.cli_upgrade``). A newer version followed turns these back on.
CLI_UPGRADE_KO = "CLI 업데이트가 필요해 껐습니다"
#: Drifts kept per harness for a rollback to answer (``Manager.drift_off``).
DRIFT_OFF_KEEP = 32


def harness_off_reason(detail: str) -> str:
    return f"{HARNESS_OFF_KO}: {strip_controls(detail)[:200]}"[:300]


def kv_resume(card_id: str) -> str:
    """The snapshot a stopped attempt left for the card's next attempt (§11.2)."""
    return f"card:{card_id}:resume_seed"


def kv_uncollected(card_id: str) -> str:
    """Files the card's last attempt left uncollected (DN-22): {attempt, paths, more, bytes}."""
    return f"card:{card_id}:uncollected"


def _disk_short(dec: Any) -> bool:
    """The admission decision was refused for free disk below the floor (§17.3)."""
    nums = getattr(dec, "numbers", None) or {}
    free, floor = nums.get("disk_free"), nums.get("disk_floor")
    return isinstance(free, (int, float)) and isinstance(floor, (int, float)) and free < floor


def _overlap(a: tuple[str, ...], b: tuple[str, ...]) -> bool:
    return any(protected.globs_may_overlap(x, y) for x in a for y in b)
