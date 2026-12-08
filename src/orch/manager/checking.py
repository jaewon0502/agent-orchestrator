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

DN-18: once a test card's red check passed, each build card naming it runs its
criteria in R2 on the start tree the pin would give it (``_run_previews``). A
test placed where that build does not carry it fails the red check; a problem of
the build card itself holds it as the test card is pinned, before any paid build
(``hold_previewed_builds``). The results are stored (``BUILD_PREVIEW``) and reused
when the same attempt is checked again.
"""

from __future__ import annotations

import dataclasses
import traceback
from collections.abc import Iterable, Sequence
from typing import Any

from orch import acceptance, events, gitops, pipeline, sizing
from orch import cards as cards_mod
from orch.acceptance import PinError
from orch.control.schema import DOCKER_KINDS
from orch.gitops import Canonical, RepoLockTimeout
from orch.handoff import HANDOFF_BLOCKED_REASON, STATUS_BLOCKED, UNVERIFIED, WorkerClaims
from orch.manager.merging import _whole_text  # the size note's reader (DN-40)
from orch.manager.r2places import (
    R2PlaceMixin,
    check_key,
    missing_runner,
    preview_from_record,
    preview_hold_reason,
    preview_key,
    preview_record,
)
from orch.manager.repos import (
    build_cards_of,
    criterion_from_json,
    e2e_red_base,
    goal_acceptance,
    kv_checks,
    kv_full_test,
    last_success,
    load_card_pin,
    test_card_ids,
    test_card_paths,
)
from orch.manager.schedule import (
    INFRA_BACKOFF_S,
    INFRA_HOLD_AFTER,
    INFRA_HOLD_PREFIX,
    build_card_pin,
    kv_resume,
)
from orch.model import (
    AttemptRecord,
    Card,
    CardKind,
    CardState,
    CheckOutcome,
    CheckPurpose,
    HoldKind,
    Size,
    VerdictValue,
)
from orch.runners.base import StoppableBackend
from orch.store import repo as store
from orch.types import Outcome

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
#: DN-01: the change is one a judge FAILed in this lineage (§8.5): counted without checks.
SAME_AS_FAIL_KO = "FAIL 판정을 받은 내용과 같아 검사·판정 없이 실패로 셉니다"
#: DN-17 (a): told to the judge when the checked attempt ended without a structured report.
NO_STATUS_JUDGE_KO = f"- 작업자 정형 보고 없음: 작업자 주장 {UNVERIFIED}, 위 결정적 검사로만 확인함"


#: DN-18: one build card's preview as the worker returns it: (build card id, its
#: ``preview_key``, the outcome, the stored outcome when it was reused).
Preview = tuple[str, str, pipeline.PreviewOutcome, CheckOutcome | None]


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


class CheckMixin(R2PlaceMixin):
    def _check_jobs(self) -> dict[str, dict[str, Any]]:
        """card id -> where and on what its running checks run (DN-13, DN-21). Main thread."""
        return self.__dict__.setdefault("_check_job_ctx", {})

    def r2_wait_ko(self) -> str:
        """Why R2 work waits: the first enabled docker host's reason (DN-19, DN-21)."""
        if self.config is not None:
            hosts = sorted(self.config.hosts.values(), key=lambda h: h.kind != "docker_remote")
            for host in hosts:
                backend = self._r2_backends.get(host.id)
                if host.enabled and host.kind in DOCKER_KINDS and backend is not None:
                    why = self.r2_place_ready(host, backend).why_ko
                    if why:
                        return why
        return R2_BROKEN_KO if self.r2_errors else NO_R2_KO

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
            self.waiting_reason[card.id] = self.r2_wait_ko()
            self._nonexec_first(card)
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
        previews: list[dict[str, Any]] = []  # DN-18: the build cards' previews (_run_previews)
        cid_globs: tuple[str, ...] = ()  # the judge's exclusions (DN-01, _dispatch_judge)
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
            cid_globs = pin.paths
            pin = build_card_pin(pin, card, tcard, repo_cards)
        elif card.spec.kind is CardKind.TEST:
            required = test_card_ids(card, repo_cards)
            build_tests = red_check_builds(card, repo_cards)
            previews = self._preview_builds(card, att, repo_cards, r2)
            if card.state is CardState.CHECKING:
                self.set_card_state(card, CardState.RED_CHECK, expect=CardState.CHECKING)
        full_test = criterion_from_json(store.kv_get(self.conn, kv_full_test(card.repo_id)))
        base_tree = canonical.tree_of(att.base_sha)
        # P1a-DEFAULT (§3.2 item 6, 2026-12-08): when the end-to-end card's attempt started
        # after a build of its goal merged, its red check measures against the attempt base
        # with the goal's build work undone; on the attempt base itself the build already
        # makes its tests pass.
        red_base_tree: str | None = None
        if card.spec.kind is CardKind.TEST and card.spec.end_to_end:
            red_base_tree = e2e_red_base(self.conn, canonical, card, att.base_sha, repo_cards)
        measured = red_base_tree or base_tree  # what the R2 runs compare against
        cache = self.baselines.setdefault(card.repo_id, {})
        self.load_baseline(card.repo_id, cache, measured, full_test, r2)  # DN-13
        key = check_key(
            card,
            phase="attempt",
            base_tree=measured,
            pin=pin,
            full_test=full_test,
            acc_paths=acc_paths,
            goal_ids=goal_ids,
            r2=r2,
        )
        ctx = {"host": r2.host_id, "key": key, "from_tree": att.start_tree, "tree": att.result_tree}
        job = {
            "card": card,
            "attempt_id": att.id,
            "base_tree": base_tree,
            "from_tree": att.start_tree,
            "candidate_tree": att.result_tree,
            "acceptance_paths": acc_paths,
            "goal_test_ids": goal_ids,
            "required": required,
            "build_tests": build_tests,
            "red_base_tree": red_base_tree,
            "pin": pin,
            "full_test": full_test,
            "r2": r2,
            "baseline_cache": cache,
            "cid_globs": cid_globs,
            # DN-17 (b), owner: a blocked attempt is held with its check report, so the
            # DN-01 shortcut (a strike without checks) is not taken for it.
            "fail_cids": frozenset() if self._ended_blocked(att.id) else self._lineage_fail_cids(card),
            "previews": previews,
            "repo_cards": repo_cards,
            "base_sha": att.base_sha,
        }
        side = self.side_job(card.id, "checks")
        # §11.2: a stop cancels the running R2 job (docker kill) through its backend.
        job["r2"] = dataclasses.replace(r2, backend=StoppableBackend(r2.backend, side.stop))
        self.busy[card.id] = "checks"
        self._check_jobs()[card.id] = ctx
        try:
            self.spawn(f"checks-{att.id}", self._checks_job, canonical, job)
        except BaseException:
            self.busy.pop(card.id, None)
            self.side_jobs.pop(card.id, None)
            self._check_jobs().pop(card.id, None)
            raise
        self.waiting_reason.pop(card.id, None)  # a lock or R2 wait is over

    def _preview_builds(
        self, card: Card, att: AttemptRecord, repo_cards: Sequence[Card], r2: pipeline.R2Plan
    ) -> list[dict[str, Any]]:
        """Main thread (DN-18): the build cards naming test card ``card`` whose criteria
        run on their would-be start trees once its red check passed (``_run_previews``),
        each with its stored result for these inputs (``preview_key``), if any."""
        out: list[dict[str, Any]] = []
        if not att.result_tree:
            return out
        for b in build_cards_of(card, repo_cards):
            if not b.spec.done_criteria:
                continue
            provided = tuple(cards_mod.provided_paths(b.spec, repo_cards))
            pending = self._deps_pending(b, card, att, repo_cards)
            key = preview_key(b, card, repo_cards, provided, r2, deps_pending=pending)
            rec = store.get_check_result(
                self.conn,
                repo_id=card.repo_id,
                purpose=CheckPurpose.BUILD_PREVIEW,
                tree=att.result_tree,
                config_key=key,
                from_tree=att.start_tree,
            )
            cached = preview_from_record(b.id, rec) if rec is not None else None
            stored = rec.outcome if rec is not None else None
            out.append(
                {
                    "build": b,
                    "provided": provided,
                    "deps_pending": pending,
                    "key": key,
                    "cached": cached,
                    "stored": stored,
                }
            )
        return out

    def _deps_pending(
        self, build: Card, test_card: Card, att: AttemptRecord, repo_cards: Sequence[Card]
    ) -> bool:
        """Main thread (DN-18): a card ``build`` waits for, transitively, other than
        ``test_card``, that may add tests (not a build card: those may not, nonexec
        ``test_added``) and was not on main when the test attempt started, so its tests are
        not on the preview's base: ``tests_min`` is left to the checks after the build."""
        by_id = {c.id: c for c in repo_cards}
        stack = list(build.spec.depends_on)
        seen = {test_card.id}
        while stack:
            cid = stack.pop()
            if cid in seen:
                continue
            seen.add(cid)
            dep = by_id.get(cid)
            if dep is None:
                continue  # another repository: no tests here
            if dep.spec.kind is not CardKind.BUILD:
                at = store.card_merged_at(self.conn, cid) if dep.state is CardState.MERGED else None
                if at is None or at > att.started_at:
                    return True
            stack += dep.spec.depends_on
            if dep.spec.acceptance is not None:
                stack.append(dep.spec.acceptance.card)
        return False

    def _run_previews(
        self, canonical: Canonical, job: dict[str, Any], report: pipeline.CheckReport
    ) -> tuple[Preview, ...]:
        """Worker thread (DN-18), after the test card's red check passed: each build card's
        criteria on the start tree the pin would give it (``pipeline.build_preview``), in
        R2, unless a stored result has these inputs. (build id, key, outcome, stored
        outcome) in order; stops at the first R2 problem that is not a missing runner (one
        only that card's command lacks is a card problem, ``_apply_previews``; one every
        check lacks fails the next previews too). Git trouble other than a busy lock leaves
        the rest unpreviewed (logged): the checks after each build stay the backstop."""
        card: Card = job["card"]
        aid = job["attempt_id"]
        red_runs = report.red.runs if report.red is not None else ()
        out: list[Preview] = []
        full: acceptance.Pin | None = None
        for i, item in enumerate(job["previews"]):
            build: Card = item["build"]
            res: pipeline.PreviewOutcome | None = item["cached"]
            if res is None:
                try:
                    if full is None:
                        full = acceptance.preview_pin(
                            canonical,
                            card_id=card.id,
                            base_commit=job["base_sha"],
                            test_result_tree=job["candidate_tree"],
                            acceptance_paths=test_card_paths(card, job["repo_cards"]),
                        )
                    narrowed = build_card_pin(full, build, card, job["repo_cards"])
                    base = job["base_sha"]
                    start = acceptance.build_start_tree(canonical, base_commit=base, pins=[narrowed])
                    res = pipeline.build_preview(
                        job["r2"],
                        canonical,
                        card=build,
                        build_id=build.id,
                        base_tree=job["base_tree"],
                        start_tree=start,
                        pin=narrowed,
                        full_pin=full,
                        red_runs=red_runs,
                        provided=item["provided"],
                        job_id=f"{aid}-pv{i}",
                        tmp_dir=self.tmp_dir,
                        deps_pending=item["deps_pending"],
                    )
                except RepoLockTimeout:
                    raise
                except Exception:
                    self._log(f"build preview of {build.id} at {aid} not run:\n" + traceback.format_exc())
                    break
            out.append((build.id, item["key"], res, item["stored"] if res is item["cached"] else None))
            if res.infra and not missing_runner(res.infra_error)[0]:
                break
        return tuple(out)

    def _apply_previews(
        self,
        card: Card,
        attempt_id: str,
        report: pipeline.CheckReport,
        previews: Sequence[Preview],
        ctx: dict[str, Any],
    ) -> pipeline.CheckReport:
        """Main thread (DN-18): store each build preview (a reused one too: it now answers
        for this attempt) and fold the findings into the test card's red check. A placement
        problem fails it (a strike: the test worker fixes it); an R2 problem makes it an R2
        problem (checked again, the stored previews reused). A build card's own problems
        wait for the pin (``hold_previewed_builds``); a runner only that card's command
        lacks in the image is one of them (DN-21)."""
        if not previews:
            return report
        from_tree, tree = ctx.get("from_tree"), ctx.get("tree")
        placement: list[pipeline.Failure] = []
        infra: tuple[str, pipeline.PreviewOutcome] | None = None
        for bid, key, res, stored in previews:
            outcome = stored or (CheckOutcome.PASS if res.ok else CheckOutcome.FAIL)
            if res.infra:
                why = self.card_runner_missing(res.infra_error)
                if why is None:
                    infra = (bid, res)
                    continue
                res = dataclasses.replace(res, infra_error=None, timed_out=False, card_problems_ko=(why,))
                outcome = CheckOutcome.NO_RUNNER
            placement += [
                pipeline.Failure(stage=pipeline.Stage.RED_CHECK, code=pipeline.PREVIEW_CODE, detail_ko=t)
                for t in res.placement_ko
            ]
            build = store.get_card(self.conn, bid)
            if build is None or not from_tree or not tree:
                continue
            with self.conn:
                store.put_check_result(
                    self.conn,
                    repo_id=card.repo_id,
                    purpose=CheckPurpose.BUILD_PREVIEW,
                    tree=tree,
                    config_key=key,
                    outcome=outcome,
                    report=preview_record(build, res),
                    from_tree=from_tree,
                    card_id=bid,
                    attempt_id=attempt_id,
                    now=self.now(),
                )
        if placement:
            return dataclasses.replace(
                report, ok=False, stage=pipeline.Stage.RED_CHECK, failures=(*report.failures, *placement)
            )
        if infra is not None:
            bid, res = infra
            return dataclasses.replace(
                report,
                ok=False,
                stage=pipeline.Stage.RED_CHECK,
                infra_error=f"build 카드 {bid} 미리 보기: {res.infra_error or '시간 초과'}",
                timed_out=res.timed_out,
            )
        return report

    def hold_previewed_builds(self, test_card: Card, attempt_id: str) -> None:
        """Main thread, in the transaction that pins ``test_card`` at ``attempt_id`` (DN-18):
        each waiting build card whose preview at that attempt found a problem of its own
        is held as a card problem before any paid run. Never fails the pin (logged)."""
        try:
            repo_cards = store.list_cards(self.conn, repo_id=test_card.repo_id)
            for b in build_cards_of(test_card, repo_cards):
                if b.state not in (CardState.WAITING, CardState.READY):
                    continue
                rec = store.latest_check_result(
                    self.conn,
                    test_card.repo_id,
                    CheckPurpose.BUILD_PREVIEW,
                    card_id=b.id,
                    attempt_id=attempt_id,
                )
                why = preview_hold_reason(rec, b)
                if why is None:
                    continue
                facts = {"check": "build_preview", "test_card": test_card.id, "attempt": attempt_id}
                self.hold_one(b, why, level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM, facts=facts)
        except Exception:
            self._log(f"build previews of {test_card.id} not applied at its pin:\n" + traceback.format_exc())

    def _ended_blocked(self, attempt_id: str) -> bool:
        """The attempt's end mark says the worker reported blocked (DN-17 b)."""
        mark = store.get_attempt_end_mark(self.conn, attempt_id)
        return mark is not None and mark.worker_status == STATUS_BLOCKED

    def _lineage_fail_cids(self, card: Card) -> frozenset[str]:
        """Content ids a judge FAILed on this card or any card of its lineage (§8.5, §3.1)."""
        rows = self.conn.execute(
            "SELECT DISTINCT v.content_id FROM verdicts v JOIN cards c ON c.id = v.card_id "
            "WHERE v.verdict = ? AND v.content_id IS NOT NULL AND v.content_id != '' AND c.lineage_id = ?",
            (VerdictValue.FAIL.value, card.lineage_id),
        )
        return frozenset(r[0] for r in rows)

    def _checks_job(self, canonical: Canonical, job: dict[str, Any]) -> None:
        """Worker thread: the change's content id (DN-01), then the §8.1 checks; never
        touches the DB. A change a judge already FAILed in the lineage is not checked:
        no R2 job, no judge (``_on_same_as_fail``)."""
        card: Card = job["card"]
        aid = job["attempt_id"]
        try:
            diff = canonical.diff_text(
                job["from_tree"], job["candidate_tree"], exclude_globs=job["cid_globs"]
            )
            cid = gitops.content_id(diff) or None
        except Exception as e:  # the checks still run; the merge-time match stays (§8.5)
            self._log(f"content id of {aid} not computed: {e!r}")
            cid = None
        if cid is not None and cid in job["fail_cids"]:
            size = self._attempt_size(canonical, card, job)
            self.post(lambda: self._after_checks_job(card, job, size))  # DN-40: still recorded
            self.post(lambda: self._on_same_as_fail(card.id, aid, cid))
            return
        if cid is not None:
            self.post(lambda: self._record_content_id(aid, cid))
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
                red_base_tree=job.get("red_base_tree"),
            )
            previews = self._run_previews(canonical, job, report) if report.ok and job.get("previews") else ()
        except Exception as e:
            err = e
            self.post(lambda: self._on_checks_done(card.id, job["attempt_id"], None, err))
            return
        size = self._attempt_size(canonical, card, job)
        self.post(lambda: self._after_checks_job(card, job, size))  # DN-13, DN-40
        self.post(lambda: self._on_checks_done(card.id, job["attempt_id"], report, None, previews))

    def _attempt_size(self, canonical: Canonical, card: Card, job: dict[str, Any]) -> Size | None:
        """Worker thread: ``sizing.actual_size`` of the attempt's change (start tree ->
        result tree, the acceptance overlay left out), as the judge's size note sees it."""
        pin = job["pin"]
        acc = card.spec.acceptance
        globs = tuple(pin.paths) if pin is not None else (tuple(acc.paths) if acc is not None else ())
        try:
            from_tree, tree = job["from_tree"], job["candidate_tree"]
            changes = canonical.changes(from_tree, tree, exclude_globs=globs)
            stats = canonical.numstat(from_tree, tree, exclude_globs=globs)
            texts = sizing.pyproject_texts(changes, lambda blob: _whole_text(canonical, blob))
            actual = sizing.actual_size(
                stats, [c.path for c in changes], acceptance_paths=globs, pyproject_texts=texts
            )
            return actual.size
        except Exception as e:  # a record only: the checks' result stands
            self._log(f"size of {job['attempt_id']} not computed: {e!r}")
            return None

    def _after_checks_job(self, card: Card, job: dict[str, Any], size: Size | None) -> None:
        """Main thread: the attempt's actual size (DN-40) and the baselines the checks
        measured (DN-13), whatever the checks' outcome."""
        if size is not None:
            with self.conn:
                store.set_attempt_size(self.conn, job["attempt_id"], size)
        self.save_baselines(card.repo_id, job["baseline_cache"], job["r2"])

    def _nonexec_first(self, card: Card) -> None:
        """DN-19: no R2 place is ready, but §8.1 items 1-2 need none. Run them once per
        attempt; a failure is applied at once, a pass leaves the card waiting for R2."""
        done: set[str] = self.__dict__.setdefault("_nonexec_first_done", set())
        if card.id in self.busy:
            return
        att = last_success(self.conn, card.id)
        if att is None or att.id in done or not att.start_tree or not att.result_tree:
            return
        done.add(att.id)
        canonical = self.canonical(card.repo_id)
        repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
        acc_paths, goal_ids = goal_acceptance([c for c in repo_cards if c.goal_id == card.goal_id])
        full_test = criterion_from_json(store.kv_get(self.conn, kv_full_test(card.repo_id)))

        def job() -> None:
            report: pipeline.CheckReport | None = None
            try:
                report = pipeline.nonexec_only(
                    canonical,
                    card=card,
                    from_tree=att.start_tree,
                    candidate_tree=att.result_tree,
                    acceptance_paths=acc_paths,
                    goal_test_ids=goal_ids,
                    full_test=full_test,
                )
            except Exception as e:  # the full checks run them again once R2 is ready
                self._log(f"nonexec of {att.id} before R2 not run: {e!r}")
            self.post(lambda: self._on_nonexec_first(card.id, att.id, report))

        self.busy[card.id] = "nonexec"
        try:
            self.spawn(f"nonexec-{att.id}", job)
        except BaseException:
            self.busy.pop(card.id, None)
            raise

    def _on_nonexec_first(self, card_id: str, attempt_id: str, report: pipeline.CheckReport | None) -> None:
        if self.busy.get(card_id) == "nonexec":
            del self.busy[card_id]
        if report is None:
            return
        att = last_success(self.conn, card_id)
        if att is None or att.id != attempt_id or card_id in self.busy:
            return
        self._on_checks_done(card_id, attempt_id, report, None)

    def _on_checks_done(
        self,
        card_id: str,
        attempt_id: str,
        report: pipeline.CheckReport | None,
        err: BaseException | None,
        previews: Sequence[Preview] = (),
    ) -> None:
        self.busy.pop(card_id, None)
        side = self.side_jobs.pop(card_id, None)
        ctx = self._check_jobs().pop(card_id, {})
        if report is not None:
            cleanup = [*report.cleanup_errors, *(p[2].cleanup_error or "" for p in previews)]
            self.report_r2_cleanup(cleanup, card=card_id, attempt=attempt_id)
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
        # DN-15/DN-17: what the attempt's own classification said (worker status).
        mark = store.get_attempt_end_mark(self.conn, attempt_id)
        blocked = mark is not None and mark.worker_status == STATUS_BLOCKED
        if err is not None:
            self._log(f"checks of {attempt_id} failed: {err!r}")
            with self.conn:
                self.emit(
                    events.Kind.CHECK_FAILED,
                    events.Level.WARN,
                    subjects=self.card_subjects(card, attempt=attempt_id),
                    payload={"stage": "manager", "reason": "검사 실행 중 관리 프로그램 오류"},
                )
            if mark is not None and blocked:
                # DN-17 (b): a blocked attempt is held, never run again from scratch.
                self._hold_blocked(card, attempt_id, None, mark, checks="error")
                return
            self.infra_retry(card, "검사 실행 중 관리 프로그램 오류", attempt_id=attempt_id)
            return
        assert report is not None
        report = self._apply_previews(card, attempt_id, report, previews, ctx)  # DN-18
        if not report.infra:  # DN-21: the place answered; DN-13: a clean result is kept
            self.r2_job_ok(ctx.get("host"))
            self.remember_check(
                card,
                purpose=CheckPurpose.ATTEMPT,
                key=ctx.get("key"),
                from_tree=ctx.get("from_tree"),
                tree=ctx.get("tree"),
                report=report,
                attempt_id=attempt_id,
            )
        if report.ok and mark is not None and blocked:
            self._hold_blocked(card, attempt_id, report, mark, checks="pass")
            return
        if report.ok:
            self.reset_infra(card.id)
            self._reset_check_infra(card.id)
            summary = report.summary_for_judge()
            if mark is not None and mark.worker_status is None and mark.outcome is Outcome.SUCCEEDED:
                summary += "\n" + NO_STATUS_JUDGE_KO  # DN-17 (a)
            with self.conn:
                store.kv_set(self.conn, kv_checks(card.id), summary, now=self.now())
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
            if mark is not None and blocked:
                # DN-17 (b): still a card problem (DN-02), with the blocked work kept.
                self._hold_blocked(
                    card, attempt_id, report, mark, checks="card_problem", kind=HoldKind.CARD_PROBLEM
                )
                return
            self.hold_one(
                card,
                report.infra_error or "",
                level=events.Level.HIGH,
                kind=HoldKind.CARD_PROBLEM,
                attempt=attempt_id,
            )
            return
        if report.infra and (why := self.card_runner_missing(report.infra_error)) is not None:
            # DN-21: only this card's command lacks its runner in the image: the card is
            # held (DN-02: until the card or the image changes); the place stays up.
            self.reset_infra(card.id)
            self._reset_check_infra(card.id)
            if mark is not None and blocked:
                self._hold_blocked(
                    card, attempt_id, report, mark, checks="card_problem", kind=HoldKind.CARD_PROBLEM, why=why
                )
                return
            self.hold_one(card, why, level=events.Level.HIGH, kind=HoldKind.CARD_PROBLEM, attempt=attempt_id)
            return
        if report.infra:
            if self.r2_job_failed(ctx.get("host"), card.id, report.infra_error):
                # DN-21: the place is down: the card waits for it, nothing is counted.
                self.waiting_reason[card.id] = self.r2_wait_ko()
                return
            self._retry_checks(
                card,
                f"검사 장소 문제: {report.infra_error or '시간 초과'}",
                attempt_id,
                blocked=mark if blocked else None,
            )
            return
        if mark is not None and blocked:
            self._hold_blocked(card, attempt_id, report, mark, checks="fail")
            return
        self.reset_infra(card.id)  # R2 answered: the infra failures are no longer in a row
        self._reset_check_infra(card.id)
        no_status = mark is not None and mark.worker_status is None
        self.save_handoff(
            card,
            head_sha=self.wip_head(self.canonical(card.repo_id), attempt_id),
            # DN-17 (a): no report: the worker's (empty) claims are marked unverified.
            claims=WorkerClaims() if no_status else None,
            outcome="task_fail",
            reason=reason,
            extra={"check_report": report.handoff_ko()[:4000], **self._attempt_facts(card.id, attempt_id)},
        )
        self.strike(card, reason, attempt_id=attempt_id)

    def _record_content_id(self, attempt_id: str, cid: str) -> None:
        with self.conn:
            store.set_attempt_content_id(self.conn, attempt_id, cid)

    def _on_same_as_fail(self, card_id: str, attempt_id: str, cid: str) -> None:
        """DN-01: the attempt made a change a judge FAILed in this lineage. It is counted as
        that FAIL (verifier_fail) with its findings handed over, before any R2 job or judge
        run; the merge-time BLOCKED_FAIL and ``_fail_pinned`` stay as safety nets."""
        self.busy.pop(card_id, None)
        side = self.side_jobs.pop(card_id, None)
        self._check_jobs().pop(card_id, None)  # no R2 job ran (DN-13 context)
        card = store.get_card(self.conn, card_id)
        if card is None or card.state not in (CardState.CHECKING, CardState.RED_CHECK):
            return
        if self.side_dropped(card_id, side):
            return
        self._record_content_id(attempt_id, cid)
        fails = store.lineage_fails_by_patch_id(self.conn, card.id, "", content_id=cid)
        if not fails:  # cannot happen (FAILs stay); the next tick checks it as usual
            return
        why = f"{SAME_AS_FAIL_KO} ({fails[-1].id})"
        self.reset_infra(card.id)
        self._reset_check_infra(card.id)
        self.save_handoff(
            card,
            head_sha=self.wip_head(self.canonical(card.repo_id), attempt_id),
            verdict=fails[-1].verdict,
            outcome="verifier_fail",
            reason=why,
        )
        self.strike(card, why, attempt_id=attempt_id, verdict_id=fails[-1].id)

    def _hold_blocked(
        self,
        card: Card,
        attempt_id: str,
        report: pipeline.CheckReport | None,
        mark: store.AttemptEndMark,
        *,
        checks: str,
        kind: HoldKind = HoldKind.BLOCKED,
        why: str | None = None,
    ) -> None:
        """DN-17 (b, c), owner 2026-12-07: a blocked attempt with a change. Whatever its
        checks gave (``checks``: pass, fail, card_problem, or error / infra when they could
        not finish), the card is held (never judged, no strike, never run again from
        scratch) with the check report as hold facts, plus the card's pinned test ids on a
        fail. Its snapshot becomes the resume seed, so the attempt after an unhold goes on
        from it (``_resume_seed``). A card problem keeps its kind (DN-02)."""
        self.reset_infra(card.id)
        self._reset_check_infra(card.id)
        text = report.handoff_ko()[:4000] if report is not None else ""
        facts: dict[str, Any] = {"checks": checks, "check_report": text}
        if checks == "fail":
            acc = card.spec.acceptance
            facts["test_ids"] = list(acc.test_ids) if acc is not None else []
        if why is None and kind is HoldKind.CARD_PROBLEM and report is not None:
            why = report.infra_error or ""
        if why is not None:
            facts["blocked_reason"] = mark.blocked_reason or ""
        else:
            why = f"blocked: {mark.blocked_reason}"
        said = mark.claims or {}
        claims = WorkerClaims(
            done=str(said.get("done") or ""),
            remaining=str(said.get("remaining") or ""),
            caution=str(said.get("caution") or ""),
            ruled_out=tuple(str(x) for x in said.get("ruled_out") or ()),
        )
        att = store.get_attempt(self.conn, attempt_id)
        with self.conn:
            if att is not None and att.result_tree:
                seed = {"attempt": attempt_id, "start_tree": att.start_tree, "tree": att.result_tree}
                store.kv_set(self.conn, kv_resume(card.id), seed, now=self.now())
        self.save_handoff(
            card,
            head_sha=self.wip_head(self.canonical(card.repo_id), attempt_id),
            claims=claims,
            outcome=Outcome.SUCCEEDED.value,
            reason=why,
            extra={
                "check_report": text,
                HANDOFF_BLOCKED_REASON: mark.blocked_reason or "",
                **self._attempt_facts(card.id, attempt_id),
            },
        )
        level = events.Level.HIGH if kind is HoldKind.CARD_PROBLEM else events.Level.WARN
        self.hold_one(card, why, level=level, kind=kind, facts=facts, attempt=attempt_id)

    def _retry_checks(
        self, card: Card, reason: str, attempt_id: str, *, blocked: store.AttemptEndMark | None = None
    ) -> None:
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
            if n >= INFRA_HOLD_AFTER and blocked is not None:
                store.kv_set(self.conn, key, None, now=now)
                self._hold_blocked(card, attempt_id, None, blocked, checks="infra")  # DN-17 (b)
                return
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
