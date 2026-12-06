"""CHECKING / RED_CHECK: the §8.1 deterministic checks of one attempt (DESIGN §3.2 item 6, §8.1).

Test cards run nonexec and the red check (RED_CHECK); build, chore and plan
cards run nonexec, the acceptance criteria and the full tests in R2. The work
runs on a worker thread (``pipeline.run_checks``); the main thread applies the
result: pass -> JUDGING, a task failure -> strike. An R2 problem is not counted
(§5): the worker's result stays and the same attempt is checked again after a
backoff, so a dead R2 place costs no new paid run; INFRA_HOLD_AFTER in a row hold
the card. A busy repository lock is nobody's fault: the same attempt is checked
again shortly. A stop (§11.2) cancels the running R2 job and its result is not
applied; the card keeps its state.
"""

from __future__ import annotations

import dataclasses
import traceback
from collections.abc import Iterable
from typing import Any

from orch import events, pipeline
from orch.acceptance import PinError
from orch.gitops import Canonical, RepoLockTimeout
from orch.manager.repos import (
    criterion_from_json,
    goal_acceptance,
    kv_checks,
    kv_full_test,
    last_success,
    load_card_pin,
    test_card_ids,
)
from orch.manager.schedule import INFRA_BACKOFF_S, INFRA_HOLD_AFTER, INFRA_HOLD_PREFIX, build_card_pin
from orch.model import Card, CardKind, CardState, HoldKind
from orch.runners.base import StoppableBackend
from orch.store import repo as store

#: P1a-DEFAULT: a card may wait for R2 with this note in `orch top`.
NO_R2_KO = "검사 장소(R2)가 없습니다: hosts.toml에서 docker 장소를 켜고 반영하세요"
#: An enabled docker host whose R2 backend could not be built (the event says why).
R2_BROKEN_KO = "R2 장소를 쓸 수 없습니다: orch events 확인"
LOCK_WAIT_KO = "저장소가 잠겨 있어 잠시 뒤 다시 검사합니다"
DISPATCH_FAILED_KO = "검사를 시작하지 못했습니다: 관리 프로그램 오류 (orch events 확인)"
#: P1a-DEFAULT: checks that found the repository lock busy run again after this long,
#: for the same attempt, not counted (§5: not the card's fault, not an R2 failure).
CHECK_LOCK_RETRY_S = 10.0
#: An R2 problem: the same attempt's result waits for its checks again.
CHECK_R2_RETRY_KO = "검사 장소 문제로 같은 작업 결과를 잠시 뒤 다시 검사합니다"


def kv_check_infra(card_id: str) -> str:
    """R2 problems in a row while checking one attempt: {"attempt": id, "n": count}.
    Not the attempt-level infra streak (``kv_infra``): transient worker runs before a
    successful one say nothing about the R2 place."""
    return f"card:{card_id}:check_infra_streak"


def red_check_builds(test_card: Card, repo_cards: Iterable[Card]) -> tuple[pipeline.BuildTests, ...]:
    """The build cards naming ``test_card``, for its red check's placement rule.

    A cancelled one comes with its paths and no ids: like ``build_card_pin``, whose other
    builds include it, none of its pinned tests ride with a build, so a failing test
    there is not one that reaches main (``pipeline.placement_problems``).
    """
    return tuple(
        (
            b.id,
            tuple(b.spec.acceptance.paths),
            tuple(b.spec.acceptance.test_ids) if b.state is not CardState.CANCELLED else (),
        )
        for b in repo_cards
        if b.spec.kind is CardKind.BUILD
        and b.spec.acceptance is not None
        and b.spec.acceptance.card == test_card.id
    )


class CheckMixin:
    def _check_retry_at(self) -> dict[str, float]:
        """card id -> no checks before this time (a busy repository lock). Main thread."""
        return self.__dict__.setdefault("_check_retry", {})

    def _dispatch_checks(self) -> None:
        if self.full_stop() or self._stopping.is_set():
            return
        cards = store.list_cards(self.conn, states=[CardState.CHECKING, CardState.RED_CHECK])
        retry = self._check_retry_at()
        ids = {card.id for card in cards}
        for cid in [c for c in retry if c not in ids]:
            del retry[cid]
        if not cards:
            return
        stops = self.stops()
        now = self.now()
        first_error: Exception | None = None
        for card in cards:
            if card.id in self.busy or self.card_stopped(card.id, stops):
                continue
            if retry.get(card.id, now) > now:
                continue
            retry.pop(card.id, None)
            # One card that raises must not keep the others of this phase from their checks.
            try:
                self._dispatch_check(card)
            except Exception as e:
                self._log(f"checks of {card.id} not started:\n" + traceback.format_exc())
                if self.conn is not None and self.conn.in_transaction:
                    self.conn.rollback()
                self.waiting_reason[card.id] = DISPATCH_FAILED_KO
                first_error = first_error or e
        if first_error is not None:
            raise first_error  # the tick logs it once the phase is over

    def _dispatch_check(self, card: Card) -> None:
        r2 = self.r2_plan()
        if r2 is None:
            self.waiting_reason[card.id] = R2_BROKEN_KO if self.r2_errors else NO_R2_KO
            return
        att = last_success(self.conn, card.id)
        if att is None:
            self.set_card_state(card, CardState.READY, reason="검사할 작업 결과가 없습니다")
            return
        canonical = self.canonical(card.repo_id)
        repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
        goal_cards = [c for c in repo_cards if c.goal_id == card.goal_id]
        acc_paths, goal_ids = goal_acceptance(goal_cards)
        pin = None
        required = None
        build_tests: tuple[pipeline.BuildTests, ...] = ()
        if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
            tcard = next((c for c in repo_cards if c.id == card.spec.acceptance.card), None)
            try:
                pin = load_card_pin(canonical, tcard, repo_cards) if tcard is not None else None
            except PinError as e:
                self.hold_one(
                    card,
                    f"고정된 수락 테스트가 기록과 다릅니다: {e}",
                    level=events.Level.HIGH,
                    kind=HoldKind.INFRA,
                )
                return
            if pin is None:
                self.set_card_state(card, CardState.WAITING, reason="수락 테스트가 고정되지 않았습니다")
                return
            # The attempt started with only this card's part of AP(T) (§3.1, _start_attempt).
            assert tcard is not None  # a pin comes from its test card
            pin = build_card_pin(pin, card, tcard, repo_cards)
        elif card.spec.kind is CardKind.TEST:
            required = test_card_ids(card, repo_cards)
            build_tests = red_check_builds(card, repo_cards)
            if card.state is CardState.CHECKING:
                self.set_card_state(card, CardState.RED_CHECK, expect=CardState.CHECKING)
        full_test = criterion_from_json(store.kv_get(self.conn, kv_full_test(card.repo_id)))
        job = {
            "card": card,
            "attempt_id": att.id,
            "base_tree": canonical.tree_of(att.base_sha),
            "from_tree": att.start_tree,
            "candidate_tree": att.result_tree,
            "acceptance_paths": acc_paths,
            "goal_test_ids": goal_ids,
            "required": required,
            "build_tests": build_tests,
            "pin": pin,
            "full_test": full_test,
            "r2": r2,
            "baseline_cache": self.baselines.setdefault(card.repo_id, {}),
        }
        side = self.side_job(card.id, "checks")
        # §11.2: a stop cancels the running R2 job (docker kill) through its backend.
        job["r2"] = dataclasses.replace(r2, backend=StoppableBackend(r2.backend, side.stop))
        self.busy[card.id] = "checks"
        try:
            self.spawn(f"checks-{att.id}", self._checks_job, canonical, job)
        except BaseException:
            self.busy.pop(card.id, None)
            self.side_jobs.pop(card.id, None)
            raise
        self.waiting_reason.pop(card.id, None)  # a lock or R2 wait is over

    def _checks_job(self, canonical: Canonical, job: dict[str, Any]) -> None:
        """Worker thread: run the §8.1 checks; never touches the DB."""
        card: Card = job["card"]
        try:
            report = pipeline.run_checks(
                canonical,
                card=card,
                r2=job["r2"],
                base_tree=job["base_tree"],
                from_tree=job["from_tree"],
                candidate_tree=job["candidate_tree"],
                acceptance_paths=job["acceptance_paths"],
                job_id=job["attempt_id"],
                tmp_dir=self.tmp_dir,
                baseline_cache=job["baseline_cache"],
                pin=job["pin"],
                goal_test_ids=job["goal_test_ids"],
                required_test_ids=job["required"],
                full_test=job["full_test"],
                phase="attempt",
                build_tests=job.get("build_tests", ()),
            )
        except Exception as e:
            err = e
            self.post(lambda: self._on_checks_done(card.id, job["attempt_id"], None, err))
            return
        self.post(lambda: self._on_checks_done(card.id, job["attempt_id"], report, None))

    def _on_checks_done(
        self, card_id: str, attempt_id: str, report: pipeline.CheckReport | None, err: BaseException | None
    ) -> None:
        self.busy.pop(card_id, None)
        side = self.side_jobs.pop(card_id, None)
        if report is not None:
            self.report_r2_cleanup(report.cleanup_errors, card=card_id, attempt=attempt_id)
        card = store.get_card(self.conn, card_id)
        if card is None or card.state not in (CardState.CHECKING, CardState.RED_CHECK):
            return
        if self.side_dropped(card_id, side):
            # §11.2: the R2 job was cancelled (or the result came back under a stop): the
            # card keeps its state and its attempt is checked again after the resume.
            self._log(f"checks of {attempt_id} dropped: stopped")
            return
        if isinstance(err, RepoLockTimeout):
            # Other git work held the repository lock: the paid result stays, the same
            # attempt is checked again shortly, nothing is counted (§5).
            self._log(f"checks of {attempt_id} wait for the repository lock: {err!r}")
            self._check_retry_at()[card_id] = self.now() + CHECK_LOCK_RETRY_S
            self.waiting_reason[card_id] = LOCK_WAIT_KO
            return
        if err is not None:
            self._log(f"checks of {attempt_id} failed: {err!r}")
            with self.conn:
                self.emit(
                    events.Kind.CHECK_FAILED,
                    events.Level.WARN,
                    subjects=self.card_subjects(card, attempt=attempt_id),
                    payload={"stage": "manager", "reason": "검사 실행 중 관리 프로그램 오류"},
                )
            self.infra_retry(card, "검사 실행 중 관리 프로그램 오류", attempt_id=attempt_id)
            return
        assert report is not None
        if report.ok:
            self.reset_infra(card.id)
            self._reset_check_infra(card.id)
            with self.conn:
                store.kv_set(self.conn, kv_checks(card.id), report.summary_for_judge(), now=self.now())
                self.set_card_state(card, CardState.JUDGING, expect=card.state)
            return
        with self.conn:
            self.emit(
                events.Kind.CHECK_FAILED,
                events.Level.WARN if report.infra else events.Level.INFO,
                subjects=self.card_subjects(card, attempt=attempt_id),
                payload={
                    "stage": report.stage.value,
                    "infra": report.infra,
                    "failures": len(report.failures),
                },
            )
        reason = f"검사 실패({report.stage.value})"
        if report.card_problem:
            # The card names a test path no build attempt can supply (S15), asks for more
            # tests than a build can run (T14), or brings a pinned test that fails on main
            # (U0/U1/U7): the card is at fault, not the check place or the work.
            # Held at once with its own text (no retries, no infra counter, no strike).
            self.reset_infra(card.id)
            self._reset_check_infra(card.id)
            self.hold_one(
                card,
                report.infra_error or "",
                level=events.Level.HIGH,
                kind=HoldKind.CARD_PROBLEM,
                attempt=attempt_id,
            )
            return
        if report.infra:
            self._retry_checks(card, f"검사 장소 문제: {report.infra_error or '시간 초과'}", attempt_id)
            return
        self.reset_infra(card.id)  # R2 answered: the infra failures are no longer in a row
        self._reset_check_infra(card.id)
        self.save_handoff(
            card,
            head_sha=self.wip_head(self.canonical(card.repo_id), attempt_id),
            outcome="task_fail",
            reason=reason,
            extra={"check_report": report.handoff_ko()[:4000]},
        )
        self.strike(card, reason, attempt_id=attempt_id)

    def _retry_checks(self, card: Card, reason: str, attempt_id: str) -> None:
        """An R2 problem (§5 infra, not counted). P1a-DEFAULT: the worker's result is
        kept and the same attempt is checked again after INFRA_BACKOFF_S * 2**(n-1);
        a new paid worker run would not help a broken R2 place (a missing r2_image).
        INFRA_HOLD_AFTER in a row hold the card with a HIGH event, as for workers.
        Counted per attempt in ``kv_check_infra``: earlier transient worker runs of the
        card do not shorten this attempt's check retries."""
        now = self.now()
        key = kv_check_infra(card.id)
        with self.conn:
            prev = store.kv_get(self.conn, key)
            same = isinstance(prev, dict) and prev.get("attempt") == attempt_id
            n = (int(prev.get("n", 0) or 0) if same else 0) + 1
            if n >= INFRA_HOLD_AFTER:
                store.kv_set(self.conn, key, None, now=now)
                self.hold_one(
                    card,
                    f"{INFRA_HOLD_PREFIX}: {reason}",
                    level=events.Level.HIGH,
                    kind=HoldKind.INFRA,
                    attempt=attempt_id,
                )
                return
            store.kv_set(self.conn, key, {"attempt": attempt_id, "n": n}, now=now)
        self._check_retry_at()[card.id] = now + INFRA_BACKOFF_S * 2 ** (n - 1)
        self.waiting_reason[card.id] = f"{CHECK_R2_RETRY_KO}: {reason}"[:300]

    def _reset_check_infra(self, card_id: str) -> None:
        with self.conn:
            store.kv_set(self.conn, kv_check_infra(card_id), None, now=self.now())

    def report_r2_cleanup(self, errors: Iterable[str], **subjects: str | None) -> None:
        """One WARN event per R2 cleanup problem (a container or a remote temp dir that
        was not removed). The text is the pipeline's own Korean, without secrets; the
        check's outcome does not change."""
        errors = [e for e in errors if e]
        if not errors:
            return
        for e in errors:
            self._log(f"R2 cleanup problem: {e}")
        with self.conn:
            for e in errors[:10]:
                self.emit(
                    events.Kind.R2_CLEANUP, events.Level.WARN, subjects=subjects, payload={"reason": e[:300]}
                )
