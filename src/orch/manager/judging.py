"""JUDGING: one cross-vendor verdict per change (DESIGN §8.2-8.5, §4.1, §4.4, §5, §17.3).

The router picks the verify offering against the build's served model and its
requested model (§8.4). Without a judge that can satisfy decision 3 the card waits
("교차 판정자 대기", shown under 결정 필요). A judge is a worker on the Mac: it goes
through admission and holds a memory reservation while it runs (§17.3); after a
limit reset waiting judges are released at the §4.4 pace. The judge runs on a
worker thread on a read-only snapshot; a passed test card is pinned on that thread
too (git only). The main thread records the spending first, then stores the verdict
and moves the card in one transaction:

- PASS (decision 3): test card -> PINNED (refs/orch/acceptance/<id>), others -> QUEUED.
  A pin that failed for a manager-side reason (busy lock, git error) keeps the stored
  PASS and pins again later without a new judge run.
- PASS that misses decision 3 (the judge was served the build's model): that offering
  is skipped for this candidate and the card waits.
- FAIL -> verifier_fail strike. ERROR / no verdict -> another verify offering, not counted.
- PASS_CONDITIONAL: first -> READY with the findings in the handoff; on the one fix
  attempt (§5) -> strike. The fix is judged on the original findings and its own diff
  against the judged candidate (DN-16, §8.5 v4), else on the full diff.
"""

from __future__ import annotations

import json
import secrets
import shutil
import traceback
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from orch import acceptance, admission, creds, events, gitops, judge, mergeq, router, selfdeadline, sizing
from orch.acceptance import PinError
from orch.adapters.base import workspace_rule_hider
from orch.admission import Reservation
from orch.control.schema import parse_control
from orch.gitops import Canonical, GitError, RepoLockTimeout
from orch.handoff import HANDOFF_FIX_LIST, fix_list, strip_controls
from orch.manager.repos import (
    WIP_REF_PREFIX,
    goal_acceptance,
    kv_checks,
    kv_judge_target,
    kv_pc_streak,
    last_success,
    load_card_pin,
    test_card_paths,
)
from orch.manager.schedule import kv_resume
from orch.model import CardKind, CardState, Diversity, HoldKind, Offering, RoleName, VerdictValue
from orch.router import NoSelection, ReleasePacer
from orch.store import repo as store
from orch.types import Outcome

#: P1a-DEFAULT: a verify offering that gave no usable verdict is skipped for this card this long.
JUDGE_EXCLUDE_S = 15 * 60.0
#: P1a-DEFAULT: a judge held back because the build worker's process group is still alive
#: (§8.2) is tried again after this long. The verify offering is not blamed.
JUDGE_BUILDER_RETRY_S = 30.0
#: P1a-DEFAULT: after this long waiting on such a group (a reused pgid, a group that never
#: ends) the card is shown to a person (결정 필요); the judge is still tried every 30 s.
JUDGE_BUILDER_HOLD_S = 10 * 60.0
#: P1a-DEFAULT: after a manager-side error (busy repository lock, git error) while preparing
#: a judge run or pinning a passed test card, try again after this long, without blaming
#: the verify offering and, for the pin, without a new judge run.
JUDGE_INFRA_RETRY_S = 60.0
#: P1a-DEFAULT (DN-08, DN-26): this many ERROR verdicts with the same rule code (a PASS with
#: a high finding, a fix list wholly outside owns_paths, a pass that left files cut from the
#: diff unread) on one candidate hold the card instead of paying for yet another judge run
#: every JUDGE_EXCLUDE_S.
JUDGE_RULE_ERRORS_HOLD = 2
JUDGE_RULE_REPEAT_KO = "판정자가 같은 규칙 위반으로 {n}번 판정 오류를 냈습니다"
DIFF_UNREAD_HOLD_KO = "diff에서 잘린 파일을 스냅샷에서 읽지 않고 통과"
WAIT_KO = "교차 판정자 대기"
SAME_MODEL_KO = "판정한 모델이 구현 모델과 같습니다"
RELEASE_WAIT_KO = "판정 대기: 한도가 풀린 뒤 차례를 기다립니다"
PREP_FAILED_KO = "판정 준비 중 관리 프로그램 오류"
STOP_DROPPED_KO = "정지 중이라 판정 결과를 쓰지 않음: 정지를 풀면 다시 판정합니다"
STOP_ROUTE_DROPPED_KO = "판정자를 멈춰 판정 결과를 쓰지 않음: 다른 판정자로 다시 판정합니다"
SHUTDOWN_DROPPED_KO = "관리 프로그램 종료로 판정 결과를 쓰지 않음: 다시 시작하면 다시 판정합니다"
DISPATCH_FAILED_KO = "판정을 시작하지 못했습니다: 관리 프로그램 오류 (orch events 확인)"
#: kv key of the running judge CLIs: {card id: {"pgid": int, "dir": judge dir}}. Start-up
#: recovery ends a group still alive and still ours (§2.1, §7.3), before JUDGING cards are
#: dispatched again.
KV_JUDGE_RUNS = "judges:running"
#: Judge work directories under the manager's tmp dir (start-up recovery removes leftovers).
JUDGE_DIR_PREFIX = "judge-"

#: Stages of a judge job; an error is blamed by the stage it happened in.
_OFFERING, _EXE, _PREP, _RUN = "offering", "exe", "prep", "run"

#: candidate judged: (build attempt id, head of a re-judged merge candidate or None).
CandidateKey = tuple[str, str | None]
#: (model_vendor, model) of an offering.
Identity = tuple[str, str]


def judge_run_id(attempt_id: str) -> str:
    """The run id of a judge run of ``attempt_id`` for probation rollbacks
    (``apply_router_actions``, ``on_cli_rollback``): never an attempt's own id."""
    return f"judge:{attempt_id}"


def kv_judge_pass(card_id: str) -> str:
    """A stored PASS of a test card waiting for its acceptance pin: {"verdict", "attempt"}."""
    return f"card:{card_id}:judge_pass_pending"


@dataclass
class JudgeState:
    """The manager's in-memory judge bookkeeping (main thread only).

    P1a-DEFAULT: none of it is kept across a manager restart. A candidate whose
    same-model PASS was recorded is judged once more after a restart, and the §4.4
    release pacing starts over.
    """

    #: card id -> (candidate, verify offering id -> the (vendor, model) it had when its PASS
    #: missed decision 3 on it). A policy apply that gives the id another model lifts the skip.
    same_model: dict[str, tuple[CandidateKey, dict[str, Identity]]] = field(default_factory=dict)
    #: card id -> no judge run (or pin retry) for it before this time.
    retry_at: dict[str, float] = field(default_factory=dict)
    #: card id -> expected peak of its running judge (§17.3 reservation).
    running: dict[str, int] = field(default_factory=dict)
    #: §4.4 release pacing of cards that waited on an exhausted verify limit.
    pacer: ReleasePacer = field(default_factory=ReleasePacer)
    #: card id -> when its build worker's group was first found alive (§8.2), until a judge starts.
    builder_since: dict[str, float] = field(default_factory=dict)
    #: cards whose judge preparation failed on the manager's side since their last judge run.
    prep_failed: set[str] = field(default_factory=set)
    #: applied policy snapshot id -> offering id -> (vendor, model) it named (read once).
    snapshot_models: dict[int, dict[str, Identity]] = field(default_factory=dict)


def _conditional_fix(conn: Any, card_id: str, attempt: Any) -> bool:
    """``attempt`` is the one conditional fix (§5): the first attempt after the
    PASS_CONDITIONAL attempt that produced a candidate or a counted failure.

    A fix attempt that failed (checks, task failure) used up the fix, so a later
    PASS_CONDITIONAL is a first one again. Attempts that ended without counting
    (quota, infra, shed) do not use it up.
    """
    mark = store.kv_get(conn, kv_pc_streak(card_id), None)
    if isinstance(mark, int) and not isinstance(mark, bool):
        return mark >= 1  # P1a-DEFAULT: the older counter form, kept readable
    pc_attempt = mark.get("attempt") if isinstance(mark, dict) else None
    if not pc_attempt:
        return False
    atts = store.list_attempts_for_card(conn, card_id)
    ids = [a.id for a in atts]
    if pc_attempt not in ids or attempt.id not in ids:
        return False
    i, j = ids.index(pc_attempt), ids.index(attempt.id)
    if j <= i:
        return False
    return all(a.outcome is not Outcome.SUCCEEDED and not a.counts_as_failure for a in atts[i + 1 : j])


def _whole_text(canonical: Canonical, blob: str) -> str | None:
    bt = canonical.blob_text(blob)
    return None if bt.truncated or bt.binary else bt.text


class JudgeMixin:
    @property
    def judge_state(self) -> JudgeState:
        st = self.__dict__.get("_judge_state")
        if st is None:
            st = self.__dict__["_judge_state"] = JudgeState()
        return st

    def judge_reservations(self) -> list[Reservation]:
        """Memory reservations of the running judges (§17.3), next to the attempts' own."""
        return [
            Reservation(attempt_id=f"judge:{cid}", expected_peak=peak, current=0)
            for cid, peak in self.judge_state.running.items()
        ]

    def _admission_reservations(self) -> list[Reservation]:
        res = list(self.reservations())
        have = {r.attempt_id for r in res}
        return res + [r for r in self.judge_reservations() if r.attempt_id not in have]

    def _dispatch_judges(self) -> None:
        if self.full_stop() or self._stopping.is_set():
            return
        cards = store.list_cards(self.conn, states=[CardState.JUDGING])
        js = self.judge_state
        judging_ids = {c.id for c in cards}
        js.pacer.retain(judging_ids)
        for d in (js.same_model, js.retry_at, js.builder_since):
            for cid in [c for c in d if c not in judging_ids]:
                del d[cid]
        js.prep_failed &= judging_ids
        if not cards:
            self.judge_waiting.clear()
            return
        stops = self.stops()
        statuses = self.offering_statuses(stops)
        now = self.now()
        for cid in [c for c in self.judge_waiting if c not in judging_ids]:
            del self.judge_waiting[cid]
        first_error: Exception | None = None
        for card in cards:
            # One card that raises must not keep the other cards from their judges.
            try:
                if self._dispatch_judge(card, js, stops, statuses, now):
                    break
            except Exception as e:
                self._log(f"judge of {card.id} not started:\n" + traceback.format_exc())
                if self.conn is not None and self.conn.in_transaction:
                    self.conn.rollback()
                self.waiting_reason[card.id] = DISPATCH_FAILED_KO
                first_error = first_error or e
        if first_error is not None:
            raise first_error  # the tick logs it once the phase is over

    def _dispatch_judge(self, card: Any, js: JudgeState, stops: Any, statuses: Any, now: float) -> bool:
        """Dispatch one JUDGING card. True: stop this pass (admission said no)."""
        if card.id in self.busy or self.card_stopped(card.id, stops):
            return False
        if js.retry_at.get(card.id, now) > now:
            return False
        js.retry_at.pop(card.id, None)
        att = last_success(self.conn, card.id)
        if att is None:
            self.set_card_state(card, CardState.READY, reason="판정할 작업 결과가 없습니다")
            return False
        canonical = self.canonical(card.repo_id)
        pending = store.kv_get(self.conn, kv_judge_pass(card.id))
        if isinstance(pending, dict):
            if card.spec.kind is CardKind.TEST and pending.get("attempt") == att.id:
                self._dispatch_pin(card, att, pending, canonical)
                return False
            with self.conn:
                store.kv_set(self.conn, kv_judge_pass(card.id), None, now=now)
        # §8.2: asked here, before any snapshot or git work, not only by run_judge.
        alive = judge.builder_alive(att.pgid)
        if alive is not None:
            self._builder_wait(card, att.id, None, alive)
            return False
        requested_ids = self._requested_build(att)
        build_vendor, requested = requested_ids[0] if requested_ids else ("", "")
        usage = store.attempt_usage(self.conn, att.id)
        build_model = (usage.served_model if usage is not None else None) or requested
        # The recorded served model can be a helper model, or a full id where the
        # route names a CLI alias: the judge must differ from both names (§8.4).
        build_aliases = tuple(i for i in requested_ids if i[1] and i != (build_vendor, build_model))
        target = store.kv_get(self.conn, kv_judge_target(card.id))
        cand_key: CandidateKey = (att.id, target.get("head") if isinstance(target, dict) else None)
        same = js.same_model.get(card.id)
        if same is not None and same[0] != cand_key:
            del js.same_model[card.id]
            same = None
        if same is None and cand_key[1] is None and att.content_id:
            same = self._same_model_from_rows(card.id, att, cand_key)
        if same is not None:
            # A policy apply keeps an offering's id when only its model changes: the
            # renamed offering is another model and may judge this candidate again.
            now_ids = {o.id: (o.model_vendor, o.model) for o in self.config.routes.get(RoleName.VERIFY, ())}
            for oid in [o for o, ident in same[1].items() if now_ids.get(o, ident) != ident]:
                del same[1][oid]
        same_ids = set(same[1]) if same is not None else set()
        if not js.pacer.may_start(card.id, now):
            self.judge_waiting.pop(card.id, None)
            self.waiting_reason[card.id] = RELEASE_WAIT_KO
            return False
        sel = router.select(
            RoleName.VERIFY,
            self.config.routes.get(RoleName.VERIFY, ()),
            statuses,
            self.bundles,
            now=now,
            exclude_ids=(*self.judge_excluded.get(card.id, {}), *sorted(same_ids)),
            build_identity=(build_vendor, build_model),
            build_aliases=build_aliases,
            size=card.spec.size_planned,
            login_busy=self.login_busy(),
        )
        if isinstance(sel, NoSelection) and sel.login_wait:
            # DN-20: the chosen judge waits for its login home (a worker or judge of that
            # CLI runs); it frees itself, so nobody needs to act.
            self.judge_waiting.pop(card.id, None)
            self.waiting_reason[card.id] = f"판정 대기: {sel.reasons_ko[0]}"
            return False
        if isinstance(sel, NoSelection):
            js.pacer.wait(card.id, sel.earliest_reset)
            reasons = [SAME_MODEL_KO] if same_ids else []
            reasons += list(sel.reasons_ko[:1])
            self._judge_wait(card, f"{WAIT_KO}: {'; '.join(reasons)}".strip())
            return False
        if not sel.satisfies_decision3:
            js.pacer.wait(card.id, sel.earliest_reset)
            self._judge_wait(card, f"{WAIT_KO}: {sel.note_ko or '다른 모델 판정자가 없습니다'}")
            return False
        self.judge_waiting.pop(card.id, None)
        # §17.3: a judge is a worker on the Mac (R0, no tests or builds). P1a-DEFAULT:
        # it is not recorded in the admission gate (it reports no init to the manager);
        # its full expected peak is reserved from the start instead.
        peak = admission.prior_peak(sel.offering.harness, card.spec.kind, runs_tests=False, builds=False)
        dec = self.places.admit(now, self._admission_reservations(), peak)
        if not dec.admit:
            self.waiting_reason[card.id] = "입장 심사: " + "; ".join(dec.reasons_ko[:3])
            return True  # one place in P1a: nothing else can start this tick
        js.pacer.started(card.id)
        self.waiting_reason.pop(card.id, None)
        repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
        acc_globs: tuple[str, ...] = ()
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
                return False
            acc_globs = pin.paths if pin is not None else tuple(card.spec.acceptance.paths)
        # DN-08: the acceptance paths this card's worker may not change (nonexec's rule).
        fixed_globs: tuple[str, ...] = ()
        if card.spec.kind in (CardKind.BUILD, CardKind.CHORE):
            goal_cards = [c for c in repo_cards if c.goal_id == card.goal_id]
            fixed_globs = tuple(dict.fromkeys((*goal_acceptance(goal_cards)[0], *acc_globs)))
        goal = store.get_goal(self.conn, card.goal_id)
        policy = self.config.policy
        conditional = _conditional_fix(self.conn, card.id, att)
        job = {
            "card": card,
            "att": att,
            "offering": sel.offering,
            "effort": sel.effort,
            "goal_prompt": goal.prompt if goal is not None else "",
            "build_model": build_model,
            "build_vendor": build_vendor,
            "build_aliases": build_aliases,
            "cand_key": cand_key,
            "rubric_version": self.config.rubric_version(),
            "rubric_text": self.config.rubrics["default"],
            "check_summary": str(store.kv_get(self.conn, kv_checks(card.id), "") or ""),
            "target": target,
            "acc_globs": acc_globs,
            "fixed_globs": fixed_globs,
            # DN-12: §4.4 rule 9 counts this card's earlier agy 429 endings with quota left.
            "agy_429_prior": store.agy_429_quota_left_count(self.conn, card.id),
            "test_paths": test_card_paths(card, repo_cards) if card.spec.kind is CardKind.TEST else (),
            "conditional_fix": conditional,
            # DN-16: the judged candidate and its findings the fix is re-judged against.
            "fix_base": self._fix_base(card.id) if conditional else None,
            "model_vendors": {
                a.model: a.vendor for per in self.config.aliases.values() for a in per.values() if a.model
            },
            "credits": bool(policy.credits.allow_google_ai_credits),
            # S21: a router disable from this run is skipped if the offering was enabled
            # or applied after it began (the attempt path passes its own start).
            "started_at": self.now(),
        }
        js.running[card.id] = peak
        self.busy[card.id] = "judge"
        job["side"] = self.side_job(card.id, "judge", sel.offering)
        job["side"].login_home = self.pick_login_home(sel.offering.harness)
        try:
            self.spawn(f"judge-{card.id}", self._judge_job, canonical, job)
        except BaseException:
            self._unbusy_judge(card.id)
            raise
        return False

    def _requested_build(self, att: Any) -> list[Identity]:
        """(vendor, model) the build attempt was requested with (§4.2: a CLI that reports
        no served model is compared by it), then any other name it may have had.

        The attempt row keeps only the offering id, and a policy apply rewrites an
        offering's model in place, so the offering's current row may name a model the
        build never ran. The applied snapshot in effect when the attempt started tells.
        P1a-DEFAULT: a snapshot applied at the same clock reading as the start counts too
        (either may have come first; the judge must differ from both). No snapshot names
        the offering: its current row.
        """
        js = self.judge_state
        rows = self.conn.execute(
            "SELECT id FROM policy_snapshots WHERE applied_at = ? OR id = "
            "(SELECT max(id) FROM policy_snapshots WHERE applied_at < ?) ORDER BY id",
            (att.started_at, att.started_at),
        ).fetchall()
        found: list[Identity] = []
        for r in rows:
            sid = int(r[0])
            models = js.snapshot_models.get(sid)
            if models is None:
                models = js.snapshot_models[sid] = self._snapshot_models(sid)
            ident = models.get(att.offering_id)
            if ident is not None and ident not in found:
                found.append(ident)
        if not found:
            st = store.get_offering(self.conn, att.offering_id)
            if st is not None:
                found.append((st.offering.model_vendor, st.offering.model))
        return found

    def _snapshot_models(self, snapshot_id: int) -> dict[str, Identity]:
        row = self.conn.execute("SELECT files FROM policy_snapshots WHERE id = ?", (snapshot_id,)).fetchone()
        try:
            config = parse_control(json.loads(row[0]))
        except Exception as e:  # unreadable by this version: the offering's current row is used
            self._log(f"policy snapshot {snapshot_id} not read: {e!r}")
            return {}
        return {o.id: (o.model_vendor, o.model) for o in config.offerings()}

    def _unbusy_judge(self, card_id: str) -> None:
        """Undo a dispatch whose worker thread did not start."""
        self.busy.pop(card_id, None)
        self.side_jobs.pop(card_id, None)
        self.judge_state.running.pop(card_id, None)

    def _judge_wait(self, card: Any, why: str) -> None:
        first = card.id not in self.judge_waiting
        self.judge_waiting[card.id] = why
        self.waiting_reason.pop(card.id, None)  # a person decides now (결정 필요)
        if first:
            with self.conn:
                self.emit(
                    events.Kind.CARD_STATE,
                    events.Level.WARN,
                    subjects=self.card_subjects(card),
                    payload={"state": CardState.JUDGING.value, "reason": why[:300]},
                )

    def _same_model_from_rows(
        self, card_id: str, att: Any, cand_key: CandidateKey
    ) -> tuple[CandidateKey, dict[str, Identity]] | None:
        """DN-01: the same-model skips of an attempt's own candidate come back from its
        verdict rows after a restart (same content id and attempt, a PASS that did not meet
        decision 3), so the offering that was served the build's model is not paid again.
        P1a-DEFAULT: an offering gone from routes.toml, or a verdict older than the applied
        control snapshot (the offering's model may have changed, as the runtime rule
        below allows), is not skipped. Main thread."""
        cur = {o.id: (o.model_vendor, o.model) for o in self.config.routes.get(RoleName.VERIFY, ())}
        snap = store.latest_policy_snapshot(self.conn)
        found: dict[str, Identity] = {}
        for r in store.verdicts_by_patch_id(self.conn, card_id, "", content_id=att.content_id):
            v = r.verdict
            if v.attempt_id != att.id or v.verdict is not VerdictValue.PASS:
                continue
            ident = cur.get(v.verifier_offering)
            if v.diversity is not Diversity.SAME_MODEL_FRESH or ident is None:
                continue
            if snap is not None and snap.applied_at > r.created_at:
                continue
            found[v.verifier_offering] = ident
        if not found:
            return None
        st = self.judge_state.same_model[card_id] = (cand_key, found)
        return st

    def _exclude_judge(self, card_id: str, offering_id: str) -> None:
        self.judge_excluded.setdefault(card_id, {})[offering_id] = self.now() + JUDGE_EXCLUDE_S
        self._persist_retry(card_id)  # kept across a restart until it expires (DN-07)

    def _retry_later(self, card_id: str, delay_s: float, why: str) -> None:
        self.judge_state.retry_at[card_id] = self.now() + delay_s
        self.waiting_reason[card_id] = why[:300]

    def _builder_wait(self, card: Any, attempt_id: str, offering_id: str | None, detail: str) -> None:
        """§8.2: the build worker's process group is still alive. Not the verify offering's
        fault: try again shortly, one event per wait, a person sees it after a while."""
        js = self.judge_state
        now = self.now()
        first = card.id not in js.builder_since
        since = js.builder_since.setdefault(card.id, now)
        if now - since >= JUDGE_BUILDER_HOLD_S:
            minutes = int(JUDGE_BUILDER_HOLD_S // 60)
            self._judge_wait(card, f"{WAIT_KO}: {judge.BUILDER_ALIVE_KO} ({minutes}분 넘게)")
            js.retry_at[card.id] = now + JUDGE_BUILDER_RETRY_S
        else:
            self._retry_later(card.id, JUDGE_BUILDER_RETRY_S, f"판정 대기: {judge.BUILDER_ALIVE_KO}")
        if first:
            self._log(f"judge of {card.id} waits for the build worker: {detail}")
            with self.conn:
                self.emit(
                    events.Kind.VERDICT,
                    events.Level.INFO,
                    subjects=self.card_subjects(card, attempt=attempt_id, offering=offering_id),
                    payload={"verdict": None, "reason": judge.BUILDER_ALIVE_KO, "detail": detail[:200]},
                )

    def _judge_setup_failed(self, card: Any, offering: Offering, stage: str, err: BaseException) -> str:
        """The verify offering could not be set up (adapter, CLI detection, credential).
        Its fault, not the card's: like a build attempt's setup failure (§4.7, §5), it is
        turned off or skipped so the router moves on to the next verify offering.

        As for attempts (``ScheduleMixin._attempt_setup_failed``): a detection that may
        pass by itself (a slow ``--version``) only skips the offering for this card; a
        keychain that did not answer pauses the offerings of that credential."""
        from orch.manager.schedule import HarnessUnavailable

        if stage == _EXE:
            hu = HarnessUnavailable.from_error(offering.harness, err)
            if hu.transient:
                reason = f"CLI 확인이 잠시 실패함: {strip_controls(hu.detail)[:200]}"
            else:
                reason = self.harness_offerings_off(offering.harness, hu.detail)
        elif isinstance(err, creds.CredentialReadError):
            reason = str(err)[:300] or "키체인을 읽지 못했습니다"  # may pass by itself
            self.keychain_pause(offering, reason)
            return reason  # the paused offerings are skipped; nothing per card to remember
        elif isinstance(err, (creds.CredentialError, KeyError)):
            reason = (
                "자격증명을 읽지 못했습니다"
                if isinstance(err, creds.CredentialError)
                else "이 하네스의 어댑터가 없습니다"
            )
            with self.conn:
                store.disable_offering(self.conn, offering.id, reason, now=self.now())
                self.emit(
                    events.Kind.OFFERING_DISABLED,
                    events.Level.WARN,
                    subjects={"offering": offering.id},
                    payload={"reason": reason},
                )
        else:
            reason = type(err).__name__
        self._exclude_judge(card.id, offering.id)  # this card moves on in any case
        return reason

    # ------------------------------------------------------------------ worker threads

    def _judge_job(self, canonical: Canonical, job: dict[str, Any]) -> None:
        """Worker thread: snapshot, judge run, pin a passed test card. Never touches the DB."""
        card, att, offering = job["card"], job["att"], job["offering"]
        side = job.get("side")
        stop = side.stop if side is not None else None
        # Outside the build attempt's directory: the judge's cwd must not sit next to the
        # worker's event log (§8.2).
        jdir = self.tmp_dir / f"{JUDGE_DIR_PREFIX}{att.id}-{secrets.token_hex(4)}"
        snap = None
        jr = pin = pin_error = pin_infra = size_note = cid = rollback = None
        stage = _OFFERING
        try:
            harness = offering.harness
            adapter = self.adapters[harness]
            stage = _EXE
            exe = self.exe_for(harness)
            stage = _OFFERING
            credential = creds.credential_for(offering, self.credential_source)
            stage = _PREP  # from here until run_judge: the manager's side (lock, git, disk)
            target = job["target"]
            if isinstance(target, dict) and target.get("tree"):
                tree, from_tree = target["tree"], target["from_tree"]
                head, patch_id = target["head"], target["patch_id"]
            else:
                tree, from_tree = att.result_tree, att.start_tree
                head = canonical.ref_value(WIP_REF_PREFIX + att.id) or att.result_tree
                patch_id, _ = mergeq.verdict_patch_id(
                    canonical,
                    start_tree=att.start_tree,
                    result_tree=att.result_tree,
                    acceptance_globs=job["acc_globs"],
                )
            diff = canonical.diff_text(from_tree, tree, exclude_globs=job["acc_globs"])
            cid = gitops.content_id(diff)  # the stored identity of this verdict (§8.5)
            fix = self._fix_delta(canonical, card.id, job.get("fix_base"), from_tree, tree, job["acc_globs"])
            size_note = self._size_note(canonical, card, from_tree, tree, job["acc_globs"])
            jdir.mkdir(mode=0o700, parents=True)
            for sub in ("home", "state", "tmp"):
                (jdir / sub).mkdir(mode=0o700)
            # P1a-DEFAULT (§7.2, §9.3): no workspace rule file the judge's CLI would put
            # into the model (agy AGENTS.md, GEMINI.md, .agents/); the diff still shows a change.
            hide = workspace_rule_hider(getattr(adapter, "capability", None))
            snap = judge.prepare_snapshot(canonical, tree, jdir / "snapshot", hide=hide)
            plan = judge.JudgePlan(
                card_id=card.id,
                attempt_id=att.id,
                card=card.spec,
                goal_prompt=job["goal_prompt"],
                offering=offering,
                effort=job["effort"],
                exe=exe,
                credential=credential,
                snapshot=snap,
                home=jdir / "home",
                state_dir=jdir / "state",
                tmpdir=jdir / "tmp",
                git_config_global=self.paths.git_config,
                timeout_s=self.judge_timeout_s,
                build_model=job["build_model"],
                build_vendor=job["build_vendor"],
                build_aliases=tuple(job["build_aliases"]),
                rubric_version=job["rubric_version"],
                rubric_text=job["rubric_text"],
                builder_pgid=att.pgid,
                head_sha=head,
                patch_id=patch_id,
                diff=diff,
                check_summary=job["check_summary"],
                source_env=self.source_env,
                model_vendors=job["model_vendors"],
                conditional_fix=job["conditional_fix"],
                fix_delta=fix,
                acceptance_globs=tuple(job.get("fixed_globs", ())),
                prior_content_blocks=int(job.get("agy_429_prior") or 0),
                allow_google_ai_credits=job["credits"],
                # §2.1: the judge ends by itself when the manager is gone (no orphan judge
                # keeps spending after a crash) and on a stop (§11.2).
                parent_pid=self.manager_pid,
                self_deadline_grace_s=float(
                    self.attempt_kwargs.get("self_deadline_grace_s", selfdeadline.DEFAULT_GRACE_S)
                ),
                stop_event=stop,
                login_home=getattr(side, "login_home", None),
            )
            kw: dict[str, Any] = {"run": self.judge_run} if self.judge_run is not None else {}
            if harness == "agy" and getattr(self, "agy_usage", None) is not None:
                # DN-12: asked once, on this thread, in the judge's own login home
                kw["agy_usage"] = self.agy_usage_in(getattr(side, "login_home", None))

            def on_spawn(pgid: int) -> None:
                self.post(lambda: self._on_judge_spawn(card.id, side, pgid, jdir))

            stage = _RUN
            jr = judge.run_judge(plan, adapter=adapter, on_spawn=on_spawn, **kw)
            passed = jr.verdict is not None and jr.verdict.verdict is VerdictValue.PASS
            stopped = stop is not None and stop.is_set()  # the verdict is dropped: no pin
            # A judge run is a run of the pinned CLI too (owner decision 3, probation).
            rollback = self.note_cli_run(
                harness,
                exe,
                launched=bool(jr.started),
                stopped=stopped,
                drift=Outcome.HARNESS_DRIFT in (jr.outcome, getattr(jr.classification, "outcome", None)),
                codes=tuple(getattr(jr.classification, "drift_codes", ()) or ()),
                card=card.id,
                upgrade=bool(getattr(jr.classification, "cli_upgrade", False)),
            )
            if card.spec.kind is CardKind.TEST and passed and jr.satisfies_decision3 and not stopped:
                pin, pin_error, pin_infra = self._pin(canonical, card, att, job["test_paths"])
        except Exception as e:
            err, failed_at, ran = e, stage, jr  # a run that finished keeps its ledger row
            self.post(
                lambda: self._on_judge_done(
                    card.id,
                    att.id,
                    offering,
                    ran,
                    None,
                    None,
                    err,
                    stage=failed_at,
                    started_at=job.get("started_at"),
                )
            )
            if rollback is not None:  # the store already rolled back: apply it all the same
                rb_err = rollback
                self.post(lambda: self.on_cli_rollback(rb_err, run_id=judge_run_id(att.id)))
            return
        finally:
            if snap is not None:
                try:
                    judge.remove_snapshot(snap)
                except Exception as e:  # a leftover snapshot is only disk space
                    self._log(f"judge snapshot cleanup failed: {e!r}")
            shutil.rmtree(jdir, ignore_errors=True)
        self.post(
            lambda: self._on_judge_done(
                card.id,
                att.id,
                offering,
                jr,
                pin,
                pin_error,
                None,
                cand_key=job["cand_key"],
                pin_infra=pin_infra,
                size_note=size_note,
                started_at=job.get("started_at"),
                content_id=cid,
            )
        )
        if rollback is not None:
            rb = rollback
            self.post(lambda: self.on_cli_rollback(rb, run_id=judge_run_id(att.id)))

    def _fix_base(self, card_id: str) -> dict[str, Any] | None:
        """DN-16 (§8.5 v4): what the one conditional fix is re-judged against, from the mark
        ``_apply_verdict`` wrote with the PASS_CONDITIONAL: the judged candidate's start tree
        and tree, and the verdict's numbered fix list (the one the fix's handoff had). Main
        thread. None (the full diff is judged): a mark without them (written before this),
        or a verdict that is not this card's PASS_CONDITIONAL with findings."""
        mark = store.kv_get(self.conn, kv_pc_streak(card_id))
        if not isinstance(mark, dict):
            return None
        start, tree, vid = mark.get("start_tree"), mark.get("tree"), mark.get("verdict")
        if not all(isinstance(v, str) and v for v in (start, tree, vid)):
            return None
        rec = store.get_verdict(self.conn, str(vid))
        if rec is None or rec.verdict.card_id != card_id:
            return None
        if rec.verdict.verdict is not VerdictValue.PASS_CONDITIONAL or not rec.verdict.findings:
            return None
        return {"start_tree": start, "tree": tree, "fix_list": fix_list(rec.verdict.findings)}

    def _fix_delta(
        self,
        canonical: Canonical,
        card_id: str,
        base: dict[str, Any] | None,
        from_tree: str,
        tree: str,
        globs: Any,
    ) -> judge.FixDelta | None:
        """Worker thread. DN-16 (§8.5 v4): the fix's own diff, from the judged candidate tree
        to the one judged now, when both stand on the same start tree. P1a-DEFAULT: otherwise
        the judge gets the full diff as on a first judgment: the fix started from a main that
        moved (§8.5 "main에서 다시 시작한다"), the judged tree is gone, or nothing differs."""
        if not base:
            return None
        if base["start_tree"] != from_tree:
            why = "it does not stand on the judged candidate's start tree"
        else:
            try:
                delta = canonical.diff_text(base["tree"], tree, exclude_globs=globs)
                changed = canonical.changes(base["tree"], tree, exclude_globs=globs)
            except GitError as e:
                why = f"the judged tree is not readable: {e}"
            else:
                if delta:
                    return judge.FixDelta(
                        fix_list=tuple(base["fix_list"]),
                        diff=delta,
                        changed_paths=tuple(c.path for c in changed),
                    )
                why = "it changed nothing against the judged candidate"
        self._log(f"fix of {card_id} judged on the full diff: {why}")
        return None

    @staticmethod
    def _pin(
        canonical: Canonical, card: Any, att: Any, test_paths: Any
    ) -> tuple[acceptance.Pin | None, str | None, str | None]:
        """(pin, PinError text, other error text). Only a PinError is the card's fault."""
        try:
            pin = acceptance.pin(
                canonical,
                card_id=card.id,
                base_commit=att.base_sha,
                test_result_tree=att.result_tree,
                acceptance_paths=test_paths,
            )
        except PinError as e:
            return None, str(e), None
        except Exception as e:  # busy lock (RepoLockTimeout), git error: the manager's side
            return None, None, f"{type(e).__name__}: {e}"
        return pin, None, None

    def _size_note(
        self, canonical: Canonical, card: Any, from_tree: str, tree: str, globs: Any
    ) -> str | None:
        """§8.3: the size of the judged diff; a Korean note when it is above the planned size."""
        try:
            changes = canonical.changes(from_tree, tree, exclude_globs=globs)
            stats = canonical.numstat(from_tree, tree, exclude_globs=globs)
            texts = sizing.pyproject_texts(changes, lambda blob: _whole_text(canonical, blob))
            actual = sizing.actual_size(
                stats, [c.path for c in changes], acceptance_paths=globs, pyproject_texts=texts
            )
            return sizing.raise_note_ko(
                card.spec.size_planned, actual, untrusted_inputs=bool(card.spec.untrusted_inputs)
            )
        except Exception as e:  # the note is a record only; the judge still runs
            self._log(f"size of {card.id} not recomputed: {e!r}")
            return None

    def _dispatch_pin(self, card: Any, att: Any, pending: dict[str, Any], canonical: Canonical) -> None:
        repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
        test_paths = test_card_paths(card, repo_cards)
        verdict_id = pending.get("verdict")
        patch_id = str(pending.get("patch_id") or "")
        self.waiting_reason.pop(card.id, None)
        self.busy[card.id] = "judge"
        side = self.side_job(card.id, "judge")

        def job() -> None:
            if side.stop.is_set():
                pin, pin_error, pin_infra = None, None, "stopped"
            else:
                pin, pin_error, pin_infra = self._pin(canonical, card, att, test_paths)
            self.post(
                lambda: self._on_pin_done(
                    card.id, att.id, verdict_id, pin, pin_error, pin_infra, side=side, patch_id=patch_id
                )
            )

        try:
            self.spawn(f"pin-{card.id}", job)
        except BaseException:
            self._unbusy_judge(card.id)
            raise

    # ------------------------------------------------------------------ results (main thread)

    def _record_judge_run(
        self,
        offering: Offering,
        jr: judge.JudgeResult,
        *,
        router: bool = True,
        started_at: float | None = None,
        run_id: str | None = None,
        login_home: Path | None = None,
    ) -> None:
        """Ledger row and router signal of one judge run, whatever happened to the card meanwhile.
        A run the manager stopped (``router`` False) says nothing about the offering."""
        with self.conn:
            if jr.started:
                u = jr.usage
                store.ledger_append(
                    self.conn,
                    offering_id=offering.id,
                    # P1a-DEFAULT: judge runs have no attempt row; the verdict keeps its cost.
                    attempt_id=None,
                    served_model=jr.served_model,
                    tokens_in=u.input_tokens if u else 0,
                    tokens_out=u.output_tokens if u else 0,
                    cache_read_tokens=u.cache_read_tokens if u else 0,
                    cache_write_tokens=u.cache_write_tokens if u else 0,
                    usd_est=jr.cost_usd,
                    duration_s=jr.run.duration_s if jr.run is not None else None,
                    ts=self.now(),
                )
            # A lock breach is stored as an ERROR verdict but still blocks that CLI
            # version (harness_drift, §7.2, §8.2), so the router hears it in both branches.
            drift = jr.verdict is not None and jr.outcome is Outcome.HARNESS_DRIFT
            if router and jr.started and jr.classification is not None and (jr.verdict is None or drift):
                self.apply_router_actions(
                    offering,
                    jr.classification,
                    jr.cli_version,
                    started_at=started_at,
                    run_id=run_id,
                    login_home=login_home,
                )

    def _on_judge_done(
        self,
        card_id: str,
        attempt_id: str,
        offering: Offering,
        jr: judge.JudgeResult | None,
        pin: acceptance.Pin | None,
        pin_error: str | None,
        err: BaseException | None,
        *,
        cand_key: CandidateKey | None = None,
        pin_infra: str | None = None,
        size_note: str | None = None,
        stage: str = _RUN,
        started_at: float | None = None,
        content_id: str | None = None,
    ) -> None:
        self.busy.pop(card_id, None)
        side = self.side_jobs.pop(card_id, None)
        self._forget_judge_run(card_id)
        js = self.judge_state
        js.running.pop(card_id, None)
        card = store.get_card(self.conn, card_id)
        dropped = card is not None and card.state is CardState.JUDGING and self.side_dropped(card_id, side)
        stopped = dropped or (side is not None and side.stop_kind is not None)
        if jr is not None:
            self._record_judge_run(
                offering,
                jr,
                router=not stopped,
                started_at=started_at,
                run_id=judge_run_id(attempt_id),
                login_home=getattr(side, "login_home", None),
            )
            js.prep_failed.discard(card_id)
            if jr.started:
                js.builder_since.pop(card_id, None)
        if stage not in (_OFFERING, _EXE):
            self.keychain_answered(offering)  # the judge thread got its credential
        if card is None or card.state is not CardState.JUDGING:
            if pin is not None:
                self._discard_pin(card_id, pin)  # nobody will record it (§3.1)
            return
        if dropped:
            # §11.2: nothing moves under a stop; the card stays JUDGING and is judged again
            # once the stop is lifted. A pin made before the stop arrived is taken back.
            if pin is not None:
                self._discard_pin(card_id, pin)
            self._log(f"judge result of {card_id} dropped: stopped")
            from orch.manager.core import SHUTDOWN, STOP_ROUTE

            # Only a full or card stop waits for a resume; an offering stop moves on to another
            # judge, and a shutdown judges again after the restart.
            kind = side.stop_kind if side is not None else None
            by_kind = {STOP_ROUTE: STOP_ROUTE_DROPPED_KO, SHUTDOWN: SHUTDOWN_DROPPED_KO}
            why = by_kind.get(kind, STOP_DROPPED_KO)
            with self.conn:
                self.emit(
                    events.Kind.VERDICT,
                    events.Level.INFO,
                    subjects=self.card_subjects(card, attempt=attempt_id, offering=offering.id),
                    payload={"verdict": None, "reason": why},
                )
            return
        subjects = self.card_subjects(card, attempt=attempt_id, offering=offering.id)
        if err is not None or jr is None:
            self._log(f"judge of {card_id} failed at {stage}: {err!r}")
            warn = True
            if stage == _PREP or isinstance(err, RepoLockTimeout):
                # Nothing ran, or a busy repository lock: not the offering's fault.
                reason = PREP_FAILED_KO
                self._retry_later(card_id, JUDGE_INFRA_RETRY_S, f"{reason}: 잠시 뒤 다시 합니다")
                warn = card_id not in js.prep_failed  # one event until a judge runs again
                js.prep_failed.add(card_id)
            elif stage in (_OFFERING, _EXE):
                reason = f"판정자 준비 실패: {self._judge_setup_failed(card, offering, stage, err)}"[:300]
            else:
                reason = "판정 실행 중 관리 프로그램 오류"
                self._exclude_judge(card_id, offering.id)
            if warn:
                with self.conn:
                    self.emit(
                        events.Kind.VERDICT,
                        events.Level.WARN,
                        subjects=subjects,
                        payload={"verdict": None, "reason": reason},
                    )
            return
        builder = next((p for p in jr.problems if p.code == judge.JUDGE_BUILDER_ALIVE), None)
        if not jr.started and builder is not None:
            # §8.2 refusal: says nothing about the verify offering; try again shortly.
            self._builder_wait(card, attempt_id, offering.id, builder.detail or "")
            return
        # The verdict and the card's move commit together: a crash in between must not
        # leave a stored verdict on a card that is judged again (§8.5).
        with self.conn:
            self._apply_verdict(
                card, attempt_id, offering, jr, pin, pin_error, cand_key, pin_infra, size_note, content_id
            )
        if pin is not None:
            self._discard_pin(card_id, pin)  # no-op when the pin was recorded

    def _apply_verdict(
        self,
        card: Any,
        attempt_id: str,
        offering: Offering,
        jr: judge.JudgeResult,
        pin: acceptance.Pin | None,
        pin_error: str | None,
        cand_key: CandidateKey | None,
        pin_infra: str | None,
        size_note: str | None,
        content_id: str | None = None,
    ) -> None:
        subjects = self.card_subjects(card, attempt=attempt_id, offering=offering.id)
        if jr.verdict is None:
            codes = self._record_judge_problems(card, attempt_id, offering, jr, None, cand_key)
            self.emit(
                events.Kind.VERDICT,
                events.Level.INFO,
                subjects=subjects,
                payload={
                    "verdict": None,
                    "outcome": jr.outcome.value,
                    "reason": jr.reason_ko,
                    **({"problems": codes} if codes else {}),
                },
            )
            self._exclude_judge(card.id, offering.id)
            return
        vid = store.insert_verdict(
            self.conn, jr.verdict, cost_usd=jr.cost_usd, now=self.now(), content_id=content_id
        )
        value = jr.verdict.verdict
        payload: dict[str, Any] = {
            "verdict": value.value,
            "diversity": jr.diversity.value,
            "findings": len(jr.verdict.findings),
        }
        codes = self._record_judge_problems(card, attempt_id, offering, jr, vid, cand_key)
        if codes:
            payload["problems"] = codes  # DN-08 / DN-26 (§8.6), recorded in judge_problems
        if size_note:
            payload["size"] = size_note  # §8.3: a raised size goes on the verdict record
        if jr.fix_delta:
            payload["fix_delta"] = True  # DN-16: judged on the fix's diff and the findings
        self.emit(
            events.Kind.VERDICT,
            events.Level.WARN if value in (VerdictValue.FAIL, VerdictValue.ERROR) else events.Level.INFO,
            subjects={**subjects, "verdict": vid},
            payload=payload,
        )
        if value is VerdictValue.ERROR:
            if self._hold_repeated_rule_error(card, attempt_id, jr, cand_key, vid):
                return
            self._exclude_judge(card.id, offering.id)
            return
        if value is VerdictValue.PASS:
            if self._fail_pinned(card, attempt_id, jr.verdict.patch_id, vid):
                return
            if not jr.satisfies_decision3:
                # The offering was served the build's model and would be again: skip it for
                # this candidate (not for 15 minutes) and wait for another model (§8.4).
                key = cand_key or (attempt_id, None)
                st = self.judge_state.same_model.get(card.id)
                if st is None or st[0] != key:
                    st = self.judge_state.same_model[card.id] = (key, {})
                st[1][offering.id] = (offering.model_vendor, offering.model)
                self._judge_wait(card, f"{WAIT_KO}: {SAME_MODEL_KO}")
                return
            if card.spec.kind is CardKind.TEST and pin is None and pin_infra is not None:
                pending = {"verdict": vid, "attempt": attempt_id, "patch_id": jr.verdict.patch_id}
                store.kv_set(self.conn, kv_judge_pass(card.id), pending, now=self.now())
                self._log(f"pin of {card.id} failed, retried later: {pin_infra}")
                self._retry_later(card.id, JUDGE_INFRA_RETRY_S, "수락 테스트 고정을 잠시 뒤 다시 합니다")
                return
            self._on_pass(card, attempt_id, vid, jr.verdict.patch_id, pin, pin_error)
            return
        if value is VerdictValue.FAIL:
            self._clear_judge_state(card.id)
            self.save_handoff(card, verdict=jr.verdict, outcome="verifier_fail", reason="판정 FAIL")
            self.strike(card, "판정 FAIL", attempt_id=attempt_id, verdict_id=vid)
            return
        # PASS_CONDITIONAL. run_judge counts it (verifier_fail) only on the one fix (§5).
        fixes = {HANDOFF_FIX_LIST: fix_list(jr.verdict.findings)}
        fixed = next((p for p in jr.problems if p.code == judge.JUDGE_FIX_ON_FIXED_PATHS), None)
        if fixed is not None:
            # DN-08: no worker of this card may change those paths: a card problem.
            self._clear_judge_state(card.id)
            self.save_handoff(card, verdict=jr.verdict, outcome="pass_conditional", reason="조건부 통과")
            self.hold_one(
                card,
                f"{judge.FIX_ON_FIXED_PATHS_KO}: {fixed.detail or ''}",
                level=events.Level.HIGH,
                kind=HoldKind.CARD_PROBLEM,
                facts={"code": fixed.code, "paths": fixed.detail or "", "verdict": vid},
                attempt=attempt_id,
                verdict=vid,
            )
            return
        if jr.counts_as_failure:
            self.save_handoff(card, verdict=jr.verdict, outcome="pass_conditional", reason="조건부 통과")
            self._clear_judge_state(card.id)
            self.strike(card, "조건부 통과가 두 번 이어짐", attempt_id=attempt_id, verdict_id=vid)
            return
        # DN-16: the fix starts from the judged tree when its start tree is the one that tree
        # was built on (``_resume_seed``), with the numbered fix list in its handoff.
        trees = self._judged_trees(card.id, attempt_id, cand_key)
        self.save_handoff(
            card, verdict=jr.verdict, outcome="pass_conditional", reason="조건부 통과", extra=fixes
        )
        # The mark also keeps what the fix is re-judged against (``_fix_base``, §8.5 v4).
        mark: dict[str, Any] = {"attempt": attempt_id, "verdict": vid}
        if trees is not None:
            mark.update(start_tree=trees[0], tree=trees[1])
        store.kv_set(self.conn, kv_pc_streak(card.id), mark, now=self.now())
        if trees is not None:
            seed = {"attempt": attempt_id, "start_tree": trees[0], "tree": trees[1]}
            store.kv_set(self.conn, kv_resume(card.id), seed, now=self.now())
        store.kv_set(self.conn, kv_judge_target(card.id), None, now=self.now())
        self.set_card_state(
            card,
            CardState.READY,
            expect=CardState.JUDGING,
            reason="조건부 통과: 지적 사항을 고쳐 다시 시도합니다",
        )

    def _hold_repeated_rule_error(
        self,
        card: Any,
        attempt_id: str,
        jr: judge.JudgeResult,
        cand_key: CandidateKey | None,
        verdict_id: str,
    ) -> bool:
        """DN-08, DN-26: the JUDGE_RULE_ERRORS_HOLD-th ERROR verdict with one rule code on
        this candidate holds the card (in the caller's transaction): a fix list wholly
        outside owns_paths is a card problem (its owns cannot satisfy the judges); a PASS
        with a high finding, or a pass that left files cut from the diff unread, goes to a
        person as an infra hold (P1a-DEFAULT). True when held."""
        for problem in jr.problems:
            if problem.code == judge.JUDGE_FIX_OUTSIDE_OWNS:
                kind, what = HoldKind.CARD_PROBLEM, judge.FIX_OUTSIDE_OWNS_KO
            elif problem.code == judge.JUDGE_PASS_WITH_HIGH:
                kind, what = HoldKind.INFRA, judge.PASS_WITH_HIGH_KO
            elif problem.code == judge.JUDGE_DIFF_UNREAD:
                kind, what = HoldKind.INFRA, DIFF_UNREAD_HOLD_KO
            else:
                continue
            n = store.count_judge_problems(
                self.conn,
                card_id=card.id,
                attempt_id=attempt_id,
                code=problem.code,
                candidate_sha=cand_key[1] if cand_key is not None else None,
            )
            if n < JUDGE_RULE_ERRORS_HOLD:
                continue
            self._clear_judge_state(card.id)
            why = f"{JUDGE_RULE_REPEAT_KO.format(n=n)} ({what}): {problem.detail or ''}"
            self.hold_one(
                card,
                why,
                level=events.Level.HIGH,
                kind=kind,
                facts={
                    "code": problem.code,
                    "count": n,
                    "detail": problem.detail or "",
                    "verdict": verdict_id,
                },
                attempt=attempt_id,
                verdict=verdict_id,
            )
            return True
        return False

    def _record_judge_problems(
        self,
        card: Any,
        attempt_id: str,
        offering: Offering,
        jr: judge.JudgeResult,
        verdict_id: str | None,
        cand_key: CandidateKey | None,
    ) -> list[str]:
        """§8.6: the run's DN-08 / DN-12 / DN-26 problem codes, per verdict and offering
        (``judge.RECORDED_CODES``), in the caller's transaction. Returns the codes."""
        out: list[str] = []
        for p in jr.problems:
            if p.code not in judge.RECORDED_CODES:
                continue
            store.record_judge_problem(
                self.conn,
                card_id=card.id,
                attempt_id=attempt_id,
                offering_id=offering.id,
                code=p.code,
                verdict_id=verdict_id,
                candidate_sha=cand_key[1] if cand_key is not None else None,
                detail=p.detail,
                now=self.now(),
            )
            out.append(p.code)
        return out

    def _judged_trees(
        self, card_id: str, attempt_id: str, cand_key: CandidateKey | None
    ) -> tuple[str, str] | None:
        """(start tree, judged tree) of the candidate this verdict judged: the merge
        candidate's (``kv_judge_target``) when it was the one judged, else the attempt's."""
        target = store.kv_get(self.conn, kv_judge_target(card_id))
        head = cand_key[1] if cand_key is not None else None
        if head is not None:
            if not isinstance(target, dict) or target.get("head") != head:
                return None
            pair = (target.get("from_tree"), target.get("tree"))
        else:
            att = store.get_attempt(self.conn, attempt_id)
            pair = (att.start_tree, att.result_tree) if att is not None else (None, None)
        return (str(pair[0]), str(pair[1])) if pair[0] and pair[1] else None

    def _on_pin_done(
        self,
        card_id: str,
        attempt_id: str,
        verdict_id: str | None,
        pin: acceptance.Pin | None,
        pin_error: str | None,
        pin_infra: str | None,
        *,
        side: Any = None,
        patch_id: str = "",
    ) -> None:
        self.busy.pop(card_id, None)
        if self.side_jobs.get(card_id) is side:
            self.side_jobs.pop(card_id, None)
        card = store.get_card(self.conn, card_id)
        if card is None or card.state is not CardState.JUDGING or self.side_dropped(card_id, side):
            if pin is not None:
                self._discard_pin(card_id, pin)  # the stored PASS pins again after the resume
            return
        if pin_infra is not None:
            self._log(f"pin of {card_id} failed, retried later: {pin_infra}")
            self._retry_later(card_id, JUDGE_INFRA_RETRY_S, "수락 테스트 고정을 잠시 뒤 다시 합니다")
            return
        with self.conn:
            if not self._fail_pinned(card, attempt_id, patch_id, verdict_id):
                self._on_pass(card, attempt_id, verdict_id, patch_id, pin, pin_error)
        if pin is not None:
            self._discard_pin(card_id, pin)  # no-op when the pin was recorded

    def _on_judge_spawn(self, card_id: str, side: Any, pgid: int, jdir: Any) -> None:
        """The judge CLI started: its group is recorded for start-up recovery and the
        human socket's peer check (main thread)."""
        if side is not None:
            side.pgid = pgid
        runs = store.kv_get(self.conn, KV_JUDGE_RUNS)
        runs = dict(runs) if isinstance(runs, dict) else {}
        runs[card_id] = {"pgid": int(pgid), "dir": str(jdir)}
        with self.conn:
            store.kv_set(self.conn, KV_JUDGE_RUNS, runs, now=self.now())

    def _forget_judge_run(self, card_id: str) -> None:
        runs = store.kv_get(self.conn, KV_JUDGE_RUNS)
        if isinstance(runs, dict) and card_id in runs:
            left = {k: v for k, v in runs.items() if k != card_id}
            with self.conn:
                store.kv_set(self.conn, KV_JUDGE_RUNS, left or None, now=self.now())

    def _discard_pin(self, card_id: str, pin: acceptance.Pin) -> None:
        """Take back a pin ref the judge thread wrote but the DB did not record (§3.1):
        pins are created once from "absent", so a leftover ref would make every later
        pin of the card fail. The runtime counterpart of ``_drop_orphan_pins``; the ref
        is deleted only while it still holds this pin's commit and only when the card
        has no recorded pin. Runs on a worker thread (the repository lock may be busy);
        the card waits for it (busy "unpin")."""
        card = store.get_card(self.conn, card_id)
        if card is None or card.acceptance_ref:
            return
        canonical = self.canonical(card.repo_id)
        self.busy[card_id] = "unpin"

        def job() -> None:
            try:
                with canonical.lock():
                    canonical.delete_ref(pin.ref, expected_old=pin.commit)
            except (GitError, RepoLockTimeout, OSError) as e:
                # Start-up recovery removes it otherwise (_drop_orphan_pins).
                self._log(f"unrecorded pin of {card_id} not removed: {e!r}")
            finally:
                self.post(lambda: self._on_unpinned(card_id))

        self.spawn(f"unpin-{card_id}", job)

    def _on_unpinned(self, card_id: str) -> None:
        if self.busy.get(card_id) == "unpin":
            del self.busy[card_id]

    def _clear_judge_state(self, card_id: str) -> None:
        self.judge_excluded.pop(card_id, None)
        self.judge_waiting.pop(card_id, None)
        js = self.judge_state
        js.same_model.pop(card_id, None)
        js.retry_at.pop(card_id, None)
        js.builder_since.pop(card_id, None)
        js.prep_failed.discard(card_id)
        js.pacer.started(card_id)
        with self.conn:
            store.kv_set(self.conn, kv_pc_streak(card_id), None, now=self.now())
            store.kv_set(self.conn, kv_judge_target(card_id), None, now=self.now())
            store.kv_set(self.conn, kv_judge_pass(card_id), None, now=self.now())
            self._persist_retry(card_id)  # the exclusions went; vendor blocks stay (DN-07)

    def _fail_pinned(self, card: Any, attempt_id: str, patch_id: str, verdict_id: str | None) -> bool:
        """§8.5: a FAIL stays with its patch-id; another verdict does not overturn it.
        A test card is pinned here, not at a merge that would check it, so tests a judge
        FAILed (on this card or its lineage, §3.1) that come back unchanged are not pinned
        on a later PASS (``verdict_id``): a verifier_fail strike, with that FAIL's findings
        handed over."""
        if card.spec.kind is not CardKind.TEST or not patch_id:
            return False
        # P1a-DEFAULT (review round 4): matched on the PASS's content id, which keeps
        # whitespace (content in a test: an assert indented into its loop) but not the git
        # version or the base (a main that moved under an edited helper file). A PASS
        # record without one (or unknown) keeps the patch-id match (the stricter side).
        mine = store.get_verdict(self.conn, verdict_id) if verdict_id else None
        cid = mine.content_id if mine is not None and mine.verdict.card_id == card.id else None
        fails = store.lineage_fails_by_patch_id(self.conn, card.id, patch_id, content_id=cid)
        if not fails:
            return False
        why = f"이 테스트는 {fails[-1].id}에서 FAIL 판정을 받은 내용과 같아 고정할 수 없습니다"
        with self.conn:
            self._clear_judge_state(card.id)
            self.save_handoff(card, verdict=fails[-1].verdict, outcome="verifier_fail", reason=why)
            self.strike(card, why, attempt_id=attempt_id, verdict_id=fails[-1].id)
        return True

    def _on_pass(
        self,
        card: Any,
        attempt_id: str,
        verdict_id: str | None,
        patch_id: str,
        pin: acceptance.Pin | None,
        pin_error: str | None,
    ) -> None:
        with self.conn:
            self._clear_judge_state(card.id)
            if card.spec.kind is CardKind.TEST:
                if pin is None:
                    why = f"수락 테스트 고정 실패: {pin_error or '알 수 없음'}"
                    self.save_handoff(card, outcome="task_fail", reason=why)
                    self.strike(card, why, attempt_id=attempt_id, verdict_id=verdict_id)
                    return
                store.set_acceptance(self.conn, card.id, pin.ref, pin.hashes_record, now=self.now())
                self.reset_strikes_for(card)  # only strikes this pin answers (DN-30)
                self.drop_stale_handoff(card.id)
                pinned = self.set_card_state(
                    card, CardState.PINNED, expect=CardState.JUDGING, payload={"files": len(pin.file_hashes)}
                )
                if pinned:
                    # DN-18: a build card whose preview at this attempt found its own problem
                    # is held now, before its first paid run (checking.hold_previewed_builds).
                    self.hold_previewed_builds(card, attempt_id)
                return
            # Strikes are reset only on merge: a PASS on a change that can still not merge
            # (a FAIL pinned to the same patch-id, §8.5) must keep counting toward the hold.
            # The handoff's earlier FAIL and check report are stale now (DN-31).
            self.drop_stale_handoff(card.id)
            mid = store.enqueue_merge(self.conn, card.repo_id, card.id, patch_id=patch_id, now=self.now())
            self.set_card_state(card, CardState.QUEUED, expect=CardState.JUDGING, payload={"merge": mid})
