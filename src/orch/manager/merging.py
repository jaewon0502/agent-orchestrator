"""QUEUED -> MERGING -> MERGED: the serial merge queue per repo (DESIGN §9.1, §2.1, §7.1, §3.1).

One merge at a time per repo. A worker thread builds the candidate (git only)
and its effective size (§8.3); the main thread asks ``mergeq.reuse_decision``;
a second worker thread reruns §8.1 on the candidate (phase "merge"); the main
thread checks the canonical repo's integrity and calls ``mergeq.commit_merge``
(compare-and-swap with the two-phase record). A build card's candidate carries
its pinned acceptance tests: main never holds acceptance tests without the
build that satisfies them (§3.1).

Card states on the merge row's side (READY on conflict, MERGED, back to QUEUED)
are moved by ``mergeq`` in the same transaction as the row (its P1a-DEFAULT).
"""

from __future__ import annotations

import dataclasses
import secrets
import traceback
from typing import Any

from orch import acceptance, events, handoff, mergeq, pipeline, sizing
from orch.acceptance import PinError
from orch.gitops import Canonical, GitError, RepoLockTimeout
from orch.manager.repos import (
    build_cards_of,
    criterion_from_json,
    goal_acceptance,
    kv_full_test,
    kv_handoff,
    kv_infra,
    kv_integrity,
    kv_judge_target,
    last_success,
    load_card_pin,
)
from orch.manager.schedule import build_card_pin
from orch.mergeq import Candidate, OutcomeKind, RecoveryKind, ReuseCode
from orch.model import Card, CardKind, CardState, CheckPurpose, GoalState, HoldKind, MergeStatus, Size
from orch.runners.base import StoppableBackend
from orch.store import repo as store

#: OWNER-OK 2026-12-06: a candidate build or recheck that fails for manager-side reasons this
#: many times in a row holds the card (like INFRA_HOLD_AFTER for attempts); before that the
#: card waits a backoff in the queue, as on the attempt path (``infra_backoff``).
MERGE_INFRA_HOLD_AFTER = 5
#: P1a-DEFAULT: a repo whose merge queue stopped on an integrity problem is checked
#: again this often; the queue moves again only once the problem is gone.
INTEGRITY_RECHECK_S = 30.0
#: P1a-DEFAULT: a commit whose update-ref failed with main unchanged (a stale
#: refs/heads/main.lock) is the repository's fault, not the card's: the repo's merge queue
#: stops like on an integrity problem and nothing is counted against its cards. A probe
#: (a ref transaction that locks main and aborts, nothing written) runs every
#: INTEGRITY_RECHECK_S; when it passes but the commit fails again, the wait doubles per
#: failure up to GIT_STOP_RECHECK_MAX_S. The probe waits GIT_PROBE_LOCK_S for the
#: repository lock (main thread).
GIT_STOP_RECHECK_MAX_S = 1800.0
GIT_PROBE_LOCK_S = 1.0
#: P1a-DEFAULT: a commit that found the repository lock busy (BUSY) keeps its checked
#: candidate and is tried again after this many seconds, doubling up to BUSY_RETRY_MAX_S;
#: only a moved main makes the queue rebuild and recheck it.
BUSY_RETRY_S = 5.0
BUSY_RETRY_MAX_S = 60.0
#: P1a-DEFAULT: full-test baselines kept per repo (one per main tree; the oldest go first).
BASELINE_CACHE_MAX = 4
STALE_ROW_KO = "카드 상태가 바뀌어 병합 대기에서 뺐습니다"
INTEGRITY_KO = "정본 저장소의 설정이나 훅이 바뀌어 이 저장소의 병합을 멈췄습니다"
GIT_STOP_KO = "git 오류로 이 저장소의 병합을 멈췄습니다. 원인이 없어지면 저절로 다시 병합합니다"
LOCK_BUSY_KO = "저장소가 잠겨 있어 잠시 뒤 다시 병합합니다"
STOP_DEFER_KO = "정지 중이라 병합을 미룸"
E2E_HOLD_KO = (
    "종단 수락 테스트는 다시 작업할 수 없어 보류합니다. 계획을 고치거나, 바뀐 것 없이 "
    "다시 검사하려면 --force와 --note로 보류를 푸세요"
)
#: DN-35: an EMPTY candidate whose tree is not main's (owner 2026-12-07: never land alone).
EMPTY_HOLD_KO = (
    "합칠 변경이 이 카드의 수락 테스트 파일뿐이라 병합하지 않습니다(수락 테스트만 main에 올리지 않음)"
)
EMPTY_IN_MAIN_FAILED_KO = "main에 이미 같은 내용이 있지만 병합 전 검사에 떨어졌습니다"
#: P1a-DEFAULT (DN-31): a merge conflict's handoff names this many paths and carries at most
#: this many characters of the attempt's own diff of them.
CONFLICT_PATHS_MAX = 50
CONFLICT_DIFF_MAX = 6000


class MergeMixin:
    # ------------------------------------------------------------------ dispatch (main thread)

    def _dispatch_merges(self) -> None:
        self._retry_busy_commits()
        if self.full_stop() or self._stopping.is_set():
            return
        self._enqueue_ready_e2e()
        if store.get_committing(self.conn):
            self._settle_committing()
        self._settle_merged()
        stops = self.stops()
        first_error: Exception | None = None
        for repo in store.list_repos(self.conn):
            if repo.id in self.merging or not self._integrity_ok(repo.id):
                continue
            # One repository that raises must not keep the others from merging.
            try:
                self._dispatch_repo_merges(repo.id, stops)
            except Exception as e:
                self._log(f"merges of {repo.id} not started:\n" + traceback.format_exc())
                if self.conn is not None and self.conn.in_transaction:
                    self.conn.rollback()
                first_error = first_error or e
        if first_error is not None:
            raise first_error  # the tick logs it once the phase is over

    def _dispatch_repo_merges(self, repo_id: str, stops: Any) -> None:
        queued = store.list_queued_merges(self.conn, repo_id)
        if not queued:
            return
        cards_by_id = {c.id: c for c in store.list_cards(self.conn, repo_id=repo_id)}
        for row in mergeq.order_queue(queued, cards_by_id):
            card = cards_by_id.get(row.card_id)
            if card is None or card.state is not CardState.QUEUED:
                with self.conn:
                    store.set_merge_status(self.conn, row.id, MergeStatus.FAILED, reason=STALE_ROW_KO)
                continue
            if self.card_stopped(card.id, stops):
                continue
            wait = self.backoff_left(card.id, self.now())
            if wait > 0:
                # §5 "백오프" after a manager-side merge failure; the cards behind it go on.
                self.waiting_reason[card.id] = f"병합을 다시 하기 전에 기다립니다({int(wait) + 1}초)"
                continue
            blockers = mergeq.merge_blockers(card, cards_by_id)
            if blockers:
                self.waiting_reason[card.id] = "먼저 병합될 카드를 기다립니다: " + ", ".join(blockers[:5])
                continue
            if self._start_merge(card, row, cards_by_id):
                break

    def _settle_committing(self) -> None:
        """Rows left COMMITTING by a failed commit: settle them like start-up recovery does."""
        for a in mergeq.recover(self.conn, self.canonicals.all(self.conn), now=self.now()):
            if a.kind is RecoveryKind.SKIPPED:
                continue
            if self.merging.get(a.repo_id) == a.card_id:
                del self.merging[a.repo_id]
                self._busy_commits().pop(a.repo_id, None)
            if self.busy.get(a.card_id) == "merge":
                del self.busy[a.card_id]
            if a.kind is RecoveryKind.MERGED:
                card = store.get_card(self.conn, a.card_id)
                if card is not None:
                    self._after_merged(card)

    def _settle_merged(self) -> None:
        """Idempotent follow-up of merges whose ``_after_merged`` was lost (a crash or an
        error right after the MERGED record): a test card whose build cards all merged is
        MERGED, and a goal whose cards all merged is DONE."""
        for tcard in store.list_cards(self.conn, states=[CardState.PINNED]):
            if tcard.spec.kind is CardKind.TEST and not tcard.spec.end_to_end:
                self._promote_test_card(tcard, store.list_cards(self.conn, repo_id=tcard.repo_id))
        for goal in store.list_goals(self.conn, states=[GoalState.ACTIVE]):
            self._check_goal_done(goal.id)

    def _enqueue_ready_e2e(self) -> None:
        """A pinned end-to-end card joins the queue once its goal's other cards merged (§3.1)."""
        for card in store.list_cards(self.conn, states=[CardState.PINNED]):
            if not card.spec.end_to_end:
                continue
            gate = mergeq.e2e_gate(card, store.list_cards(self.conn, goal_id=card.goal_id))
            if not gate.ready:
                self.waiting_reason[card.id] = gate.reason_ko
                continue
            with self.conn:
                mid = store.enqueue_merge(self.conn, card.repo_id, card.id, now=self.now())
                self.set_card_state(card, CardState.QUEUED, expect=CardState.PINNED, payload={"merge": mid})
            self.waiting_reason.pop(card.id, None)

    def _integrity_ok(self, repo_id: str) -> bool:
        stopped = self.merge_stopped.get(repo_id)
        if stopped is None:
            return True
        now = self.now()
        last = getattr(self, "_integrity_checked", {}).get(repo_id, 0.0)
        git_stop = self._git_stops().get(repo_id)
        wait = INTEGRITY_RECHECK_S
        if git_stop is not None:
            wait = min(GIT_STOP_RECHECK_MAX_S, INTEGRITY_RECHECK_S * 2 ** (git_stop[0] - 1))
        if now - last < wait:
            return False
        self.__dict__.setdefault("_integrity_checked", {})[repo_id] = now
        if self._integrity_problems(repo_id):
            return False
        if git_stop is not None and self._git_probe(repo_id, git_stop[1]) is not None:
            return False
        del self.merge_stopped[repo_id]
        with self.conn:
            self.emit(
                events.Kind.INTEGRITY,
                events.Level.INFO,
                subjects={"repo": repo_id},
                payload={"ok": True, "note": "정본 저장소가 원래대로라 병합을 다시 시작합니다"},
            )
        return True

    def _git_stops(self) -> dict[str, tuple[int, str]]:
        """repo id -> (git errors in a row, main ref) of a merge queue a commit's git error
        stopped; kept after the stop lifts until a merge of the repo succeeds (the wait)."""
        return self.__dict__.setdefault("_git_stop", {})

    def _git_probe(self, repo_id: str, ref: str) -> str | None:
        """None when main's ref can be locked again: a ``update-ref --stdin`` transaction
        that verifies main, locks it (prepare) and aborts. Nothing is written."""
        canonical = self.canonical(repo_id)
        try:
            with canonical.lock(timeout=GIT_PROBE_LOCK_S):
                cur = canonical.ref_value(ref)
                if cur is None:
                    return f"{ref} 없음"
                canonical.run(
                    ["update-ref", "--stdin"], input=f"start\nverify {ref} {cur}\nprepare\nabort\n".encode()
                )
        except (GitError, RepoLockTimeout, OSError) as e:
            self._log(f"git probe of {repo_id} failed: {e!r}")
            return str(e) or type(e).__name__
        return None

    def _stop_merges_git(self, card: Card, row: store.MergeRecord, cand: Candidate, reason: str) -> None:
        """mergeq's GIT_ERROR: the card and its row are already QUEUED. The repo's queue
        stops until the probe passes; one HIGH event per run of git errors, then WARN."""
        stops = self._git_stops()
        n = stops.get(card.repo_id, (0, ""))[0] + 1
        stops[card.repo_id] = (n, cand.main_ref)
        self.merge_stopped[card.repo_id] = f"{GIT_STOP_KO}: {reason}"
        self.__dict__.setdefault("_integrity_checked", {})[card.repo_id] = self.now()
        with self.conn:
            self.emit(
                events.Kind.INTEGRITY,
                events.Level.HIGH if n == 1 else events.Level.WARN,
                subjects={"repo": card.repo_id, "card": card.id, "merge": row.id},
                payload={"ok": False, "problems": [reason_short(reason)], "note": GIT_STOP_KO},
            )

    def _integrity_problems(self, repo_id: str) -> list[str]:
        baseline = store.kv_get(self.conn, kv_integrity(repo_id))
        if not isinstance(baseline, dict):
            return ["baseline: missing"]
        return self.canonical(repo_id).check_integrity(baseline)

    def _start_merge(self, card: Card, row: store.MergeRecord, cards_by_id: dict[str, Card]) -> bool:
        att = last_success(self.conn, card.id)
        if att is None:
            with self.conn:
                store.set_merge_status(
                    self.conn, row.id, MergeStatus.FAILED, reason="병합할 작업 결과가 없습니다"
                )
                self.set_card_state(
                    card, CardState.READY, expect=CardState.QUEUED, reason="병합할 작업 결과가 없음"
                )
            return False
        canonical = self.canonical(card.repo_id)
        repo_cards = list(cards_by_id.values())
        pin = None
        strip: tuple[str, ...] = ()
        try:
            if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
                tcard = cards_by_id.get(card.spec.acceptance.card)
                full = load_card_pin(canonical, tcard, repo_cards) if tcard is not None else None
                if full is None:
                    raise PinError("수락 테스트 고정 기록이 없습니다")
                # §3.1: a test card may serve several build cards (AP(T)); this card merges only
                # its own acceptance tests, the rest of AP(T) stays as main has it.
                strip = full.paths
                # Same pin as the start tree and checks (S10): the test card's own
                # helper files ride along, or the recheck runs without them.
                pin = build_card_pin(full, card, tcard, repo_cards)
            elif card.spec.end_to_end:
                pin = load_card_pin(canonical, card, repo_cards)
                if pin is None:
                    raise PinError("종단 수락 테스트 고정 기록이 없습니다")
        except PinError as e:
            self._merge_failed(
                card, row, f"고정된 수락 테스트가 기록과 다릅니다: {e}", hold=True, hold_kind=HoldKind.INFRA
            )
            return False
        passed = store.find_pass_by_patch_id(self.conn, card.id, row.patch_id) if row.patch_id else None
        acc_paths, goal_ids = goal_acceptance([c for c in repo_cards if c.goal_id == card.goal_id])
        job = {
            "card": card,
            "row": row,
            "att": att,
            "pin": pin,
            "strip_globs": strip,
            "verdict_id": passed.id if passed is not None else None,
            "judged_head": passed.verdict.head_sha if passed is not None else None,
            "acc_paths": acc_paths,
            "goal_ids": goal_ids,
            "full_test": criterion_from_json(store.kv_get(self.conn, kv_full_test(card.repo_id))),
            "r2": self.r2_plan(),
            "baseline_cache": self._baseline_cache(card.repo_id),
            "now": self.now(),
        }
        if job["r2"] is None:
            self.waiting_reason[card.id] = "검사 장소(R2)가 없어 병합 전 검사를 못 합니다"
            return False
        if not self.set_card_state(
            card, CardState.MERGING, expect=CardState.QUEUED, payload={"merge": row.id}
        ):
            return False
        self.merging[card.repo_id] = card.id
        self.busy[card.id] = "merge"
        side = self.side_job(card.id, "merge")
        # §11.2: a stop cancels the recheck's running R2 job through its backend.
        job["r2"] = dataclasses.replace(job["r2"], backend=StoppableBackend(job["r2"].backend, side.stop))
        try:
            self.spawn(f"candidate-{row.id}", self._candidate_job, canonical, job)
        except BaseException:
            # No worker thread: free the slot and put the card back in the queue.
            self._release(card)
            self.set_card_state(card, CardState.QUEUED, expect=CardState.MERGING)
            raise
        return True

    def _baseline_cache(self, repo_id: str) -> dict[object, Any]:
        """The repo's full-test baseline cache, trimmed to the newest BASELINE_CACHE_MAX
        main trees (a new key comes with every merge)."""
        cache = self.baselines.setdefault(repo_id, {})
        # list() copies in one step; worker threads may add keys meanwhile.
        for key in list(cache)[: max(0, len(cache) - BASELINE_CACHE_MAX + 1)]:
            cache.pop(key, None)
        return cache

    def _busy_commits(self) -> dict[str, tuple[dict[str, Any], Candidate, float, int]]:
        """repo id -> (job, checked candidate, retry time, BUSY count) of a commit waiting
        for the repository lock; the repo's merge slot stays taken meanwhile."""
        return self.__dict__.setdefault("_busy_commit_jobs", {})

    # ------------------------------------------------------------------ worker threads

    def _candidate_job(self, canonical: Canonical, job: dict[str, Any]) -> None:
        """Worker thread: the candidate commit and its effective size (git only)."""
        card: Card = job["card"]
        att = job["att"]
        pin = job["pin"]
        try:
            if card.spec.end_to_end:
                cand = mergeq.build_e2e_candidate(
                    canonical,
                    card=card,
                    base_commit=att.base_sha,
                    acceptance_commit=pin.commit,
                    acceptance_globs=pin.paths,
                    attempt_id=att.id,
                    now=job["now"],
                )
                globs: tuple[str, ...] = ()
            else:
                globs = job["strip_globs"]
                cand = mergeq.build_candidate(
                    canonical,
                    card=card,
                    base_commit=att.base_sha,
                    start_tree=att.start_tree,
                    result_tree=att.result_tree,
                    acceptance_globs=globs,
                    own_globs=pin.paths if pin is not None else (),
                    judged_head=job["judged_head"],
                    verdict_id=job["verdict_id"],
                    attempt_id=att.id,
                    now=job["now"],
                )
            size: Size = card.spec.size_planned
            if cand.ok and not cand.empty:
                main_tree = canonical.tree_of(cand.main_old)
                stats = canonical.numstat(main_tree, cand.tree, exclude_globs=globs)
                changes = canonical.changes(main_tree, cand.tree, exclude_globs=globs)
                texts = sizing.pyproject_texts(changes, lambda blob: _whole_text(canonical, blob))
                actual = sizing.actual_size(
                    stats,
                    [c.path for c in changes],
                    acceptance_paths=globs,
                    pyproject_texts=texts,
                )
                untrusted = bool(card.spec.untrusted_inputs)
                size = sizing.effective_size(card.spec.size_planned, actual, untrusted_inputs=untrusted)
                job["size_note"] = sizing.raise_note_ko(
                    card.spec.size_planned, actual, untrusted_inputs=untrusted
                )
            if not cand.ok and not card.spec.end_to_end:
                job["conflict"] = self._conflict_facts(canonical, att, cand, job["judged_head"])
        except Exception as e:
            err = e
            self.post(lambda: self._on_candidate(job, None, None, err))
            return
        self.post(lambda: self._on_candidate(job, cand, size, None))

    def _conflict_facts(
        self, canonical: Canonical, att: Any, cand: Candidate, judged_head: str | None
    ) -> dict[str, Any]:
        """Worker thread: the handoff facts of a merge conflict (DN-31): the conflicting
        paths, the tree the PASS judged and the attempt's own diff of those paths, cut at
        CONFLICT_DIFF_MAX characters (the prompt wraps it as untrusted text). Git only;
        what cannot be read is left out."""
        paths = list(cand.conflicts[:CONFLICT_PATHS_MAX])
        judged_tree = att.result_tree
        diff = ""
        try:
            if judged_head:
                judged_tree = canonical.tree_of(judged_head)
            if paths:
                own = canonical.overlay(att.start_tree, att.result_tree, paths)
                diff = canonical.diff_text(att.start_tree, own).decode("utf-8", "replace")
        except Exception as e:  # the handoff goes without them
            self._log(f"conflict diff of {cand.card_id} not read: {e!r}")
        if len(diff) > CONFLICT_DIFF_MAX:
            diff = diff[:CONFLICT_DIFF_MAX] + f"\n… ({len(diff) - CONFLICT_DIFF_MAX}자 생략)"
        return {"paths": paths, "judged_tree": judged_tree, "diff": diff}

    def _recheck_job(
        self, canonical: Canonical, job: dict[str, Any], cand: Candidate, reuse_vid: str | None
    ) -> None:
        """Worker thread: re-stamp the verdict trailer if needed, then §8.1 on the candidate."""
        card: Card = job["card"]
        try:
            if reuse_vid and cand.verdict_id != reuse_vid:
                cand = mergeq.with_verdict(canonical, cand, verdict_id=reuse_vid, now=job["now"])
            main_tree = canonical.tree_of(cand.main_old)
            pin = job["pin"]
            if card.spec.kind is CardKind.BUILD:
                from_tree = acceptance.build_start_tree(canonical, base_commit=cand.main_old, pins=[pin])
            else:
                from_tree = main_tree
            job["recheck_from_tree"] = from_tree
            done = job.get("reuse_check")
            if done is not None and done.from_tree == from_tree and done.tree == cand.tree:
                # DN-13: these exact inputs passed already (main did not move): no R2 run.
                self.post(lambda: self._on_recheck_reused(job, cand, done))
                return
            report = pipeline.run_checks(
                canonical,
                card=card,
                r2=job["r2"],
                base_tree=main_tree,
                from_tree=from_tree,
                candidate_tree=cand.tree,
                acceptance_paths=job["acc_paths"],
                job_id=f"{job['row'].id}-{secrets.token_hex(3)}",
                tmp_dir=self.tmp_dir,
                baseline_cache=job["baseline_cache"],
                pin=pin,
                goal_test_ids=job["goal_ids"],
                full_test=job["full_test"],
                phase="merge",
            )
        except Exception as e:
            err = e
            self.post(lambda: self._on_recheck(job, cand, None, err))
            return
        self.post(lambda: self.save_baselines(card.repo_id, job["baseline_cache"], job["r2"]))
        self.post(lambda: self._on_recheck(job, cand, report, None))

    # ------------------------------------------------------------------ results (main thread)

    def _merge_current(self, job: dict[str, Any]) -> Card | None:
        """The card if it is still MERGING with this row, else release the repo slot."""
        card: Card = job["card"]
        row = store.get_merge(self.conn, job["row"].id)
        cur = store.get_card(self.conn, card.id)
        if (
            cur is None
            or cur.state is not CardState.MERGING
            or row is None
            or row.status is not MergeStatus.QUEUED
        ):
            self._release(card)
            return None
        return cur

    def _release(self, card: Card) -> None:
        self.busy.pop(card.id, None)
        if self.merging.get(card.repo_id) == card.id:
            del self.merging[card.repo_id]
        job = self.side_jobs.get(card.id)
        if job is not None and job.kind == "merge":
            del self.side_jobs[card.id]

    def _merge_stopped(self, card: Card) -> bool:
        """A stop covers this merge (§11.2): the card goes back to the queue, its row stays
        queued, nothing is counted and no R2 job starts."""
        if not self.side_dropped(card.id, self.side_jobs.get(card.id)):
            return False
        self._busy_commits().pop(card.repo_id, None)
        self._release(card)
        self.set_card_state(card, CardState.QUEUED, expect=CardState.MERGING, reason=STOP_DEFER_KO)
        return True

    def _merge_aborted(self, card: Card, row: store.MergeRecord) -> None:
        """An unexpected error in a merge step on the main thread: free the repo's merge
        slot and put the card back in the queue (counted as a manager-side failure), so
        one error never stops the repo's queue. A COMMITTING row is left to recover."""
        self._release(card)
        self._busy_commits().pop(card.repo_id, None)
        try:
            cur_row = store.get_merge(self.conn, row.id)
            cur = store.get_card(self.conn, card.id)
            if (
                cur_row is not None
                and cur_row.status is MergeStatus.QUEUED
                and cur is not None
                and cur.state is CardState.MERGING
            ):
                self._merge_infra(cur, cur_row, "병합 중 관리 프로그램 오류")
        except Exception as e:
            self._log(f"merge cleanup of {row.id} failed: {e!r}")

    def _on_candidate(
        self, job: dict[str, Any], cand: Candidate | None, size: Size | None, err: BaseException | None
    ) -> None:
        card = self._merge_current(job)
        if card is None:
            return
        try:
            self._candidate_result(card, job, cand, size, err)
        except Exception:
            self._merge_aborted(card, job["row"])
            raise

    def _candidate_result(
        self,
        card: Card,
        job: dict[str, Any],
        cand: Candidate | None,
        size: Size | None,
        err: BaseException | None,
    ) -> None:
        row = job["row"]
        if self._merge_stopped(card):
            return
        if err is not None:
            self._log(f"candidate for {row.id} failed: {err!r}")
            if isinstance(err, RepoLockTimeout):
                self._merge_lock_busy(card)
            elif isinstance(err, ValueError | PinError):
                why = f"병합 후보를 만들 수 없습니다: {err}"[:300]
                self._merge_failed(card, row, why, hold=True, hold_kind=HoldKind.INFRA)
            else:
                self._merge_infra(card, row, "병합 후보를 만드는 중 오류가 났습니다")
            return
        assert cand is not None and size is not None
        if not cand.ok:
            self._release(card)
            fp = self.hold_fingerprint(card) if cand.end_to_end else None  # held as a card problem
            why = mergeq.record_conflict(
                self.conn, merge_id=row.id, candidate=cand, now=self.now(), fingerprint=fp
            )
            self._clear_judge_state(card.id)
            if not cand.end_to_end:
                self._conflict_handoff(card, job, why)
            return
        if job.get("size_note"):
            # §8.3: a size raised at merge time is recorded with the card.
            with self.conn:
                self.emit(
                    events.Kind.CARD_STATE,
                    events.Level.INFO,
                    subjects=self.card_subjects(card, merge=row.id),
                    payload={"state": CardState.MERGING.value, "size": job["size_note"][:300]},
                )
        reuse = mergeq.reuse_decision(self.conn, card=card, candidate=cand, effective_size=size)
        if reuse.code is ReuseCode.EMPTY and cand.in_main:
            # DN-35 (owner 2026-12-07): main already holds this very tree. The merge recheck
            # runs on it, and a pass closes the card as merged without a commit
            # (``_commit_step``, "already_in_main").
            self.spawn(f"recheck-{row.id}", self._recheck_job, self.canonical(card.repo_id), job, cand, None)
            return
        if reuse.code is ReuseCode.EMPTY:
            # P1a-DEFAULT (owner 2026-12-07): only this card's pinned acceptance files would
            # reach main, and acceptance tests never land alone: a person decides.
            self._merge_failed(card, row, EMPTY_HOLD_KO, hold=True, hold_kind=HoldKind.CARD_PROBLEM)
            return
        if reuse.code is ReuseCode.BLOCKED_FAIL:
            self._merge_failed(card, row, reuse.reason_ko, strike=True, verdict_id=reuse.prior_verdict_id)
            return
        if reuse.needs_fresh_judge:
            self._release(card)
            target = {
                "tree": cand.tree,
                "from_tree": self.canonical(card.repo_id).tree_of(cand.main_old),
                "head": cand.commit,
                "patch_id": cand.patch_id,
            }
            with self.conn:
                store.set_merge_status(
                    self.conn, row.id, MergeStatus.FAILED, reason=reason_short(reuse.reason_ko)
                )
                store.kv_set(self.conn, kv_judge_target(card.id), target, now=self.now())
                self.set_card_state(card, CardState.JUDGING, expect=CardState.MERGING, reason=reuse.reason_ko)
            return
        job["reuse_check"] = self.reusable_check(card, job, cand)  # DN-13
        self.spawn(
            f"recheck-{row.id}", self._recheck_job, self.canonical(card.repo_id), job, cand, reuse.verdict_id
        )

    def _on_recheck(
        self,
        job: dict[str, Any],
        cand: Candidate,
        report: pipeline.CheckReport | None,
        err: BaseException | None,
    ) -> None:
        if report is not None:
            self.report_r2_cleanup(report.cleanup_errors, card=job["card"].id, merge=job["row"].id)
        card = self._merge_current(job)
        if card is None:
            return
        try:
            self._recheck_result(card, job, cand, report, err)
        except Exception:
            self._merge_aborted(card, job["row"])
            raise

    def _on_recheck_reused(self, job: dict[str, Any], cand: Candidate, done: Any) -> None:
        """Main thread: the merge recheck reuses a stored PASS of the same inputs (DN-13)."""
        card = self._merge_current(job)
        if card is None:
            return
        try:
            if self._merge_stopped(card):
                return
            with self.conn:
                self.emit(
                    events.Kind.RECHECK_REUSED,
                    events.Level.INFO,
                    subjects=self.card_subjects(card, merge=job["row"].id),
                    payload={"from_attempt": done.attempt_id},
                )
            self._commit_step(card, job, cand)
        except Exception:
            self._merge_aborted(card, job["row"])
            raise

    def _recheck_result(
        self,
        card: Card,
        job: dict[str, Any],
        cand: Candidate,
        report: pipeline.CheckReport | None,
        err: BaseException | None,
    ) -> None:
        row = job["row"]
        if self._merge_stopped(card):
            return
        if err is not None:
            self._log(f"merge recheck of {row.id} failed: {err!r}")
            if isinstance(err, RepoLockTimeout):
                self._merge_lock_busy(card)
            else:
                self._merge_infra(card, row, "병합 전 검사 중 관리 프로그램 오류")
            return
        assert report is not None
        r2 = job.get("r2")
        if not report.infra:  # DN-21: the place answered; DN-13: a clean result is kept
            self.r2_job_ok(r2.host_id if r2 is not None else None)
            self.remember_check(
                card,
                purpose=CheckPurpose.RECHECK,
                key=job.get("check_key"),
                from_tree=job.get("recheck_from_tree"),
                tree=cand.tree,
                report=report,
                attempt_id=job["att"].id,
            )
        if report.card_problem:
            # The card, not the check place, is at fault (U0/U1/U7: a pinned test it brings
            # fails on main): requeueing repeats it. Held at once with its own text, no strike.
            self._merge_failed(
                card, row, report.infra_error or "", hold=True, hold_kind=HoldKind.CARD_PROBLEM
            )
            return
        if report.infra and (why := self.card_runner_missing(report.infra_error)) is not None:
            # DN-21: only this card's command lacks its runner in the image: held, place up.
            self._merge_failed(card, row, why, hold=True, hold_kind=HoldKind.CARD_PROBLEM)
            return
        if report.infra:
            if self.r2_job_failed(r2.host_id if r2 is not None else None, card.id, report.infra_error):
                # DN-21: the place is down: back to the queue, nothing counted.
                self._release(card)
                self.set_card_state(
                    card, CardState.QUEUED, expect=CardState.MERGING, reason=self.r2_wait_ko()
                )
                return
            self._merge_infra(card, row, f"병합 전 검사 장소 문제: {report.infra_error or '시간 초과'}")
            return
        if not report.ok:
            with self.conn:
                self.emit(
                    events.Kind.CHECK_FAILED,
                    events.Level.WARN,
                    subjects=self.card_subjects(card, merge=row.id),
                    payload={"stage": report.stage.value, "phase": "merge", "failures": len(report.failures)},
                )
            if cand.empty:
                # DN-35: main itself fails the card's checks; another attempt cannot change
                # that (its work is already there), so a person decides, as for any EMPTY.
                why = f"{EMPTY_IN_MAIN_FAILED_KO}({report.stage.value})"
                self._merge_failed(card, row, why, hold=True, hold_kind=HoldKind.CARD_PROBLEM)
                return
            self.save_handoff(
                card,
                outcome="task_fail",
                reason=f"병합 전 검사 실패({report.stage.value})",
                extra={"check_report": report.handoff_ko()[:4000]},
            )
            self._merge_failed(card, row, f"병합 전 검사 실패({report.stage.value})", strike=True)
            return
        self._commit_step(card, job, cand)

    def _retry_busy_commits(self) -> None:
        """Commits that found the lock busy: try the same checked candidate again when due."""
        pending = self._busy_commits()
        for repo_id, (job, cand, due, _n) in list(pending.items()):
            if self.now() < due:
                continue
            card = self._merge_current(job)
            if card is None:
                pending.pop(repo_id, None)
                continue
            try:
                self._commit_step(card, job, cand)
            except Exception:
                self._merge_aborted(card, job["row"])
                raise

    def _commit_step(self, card: Card, job: dict[str, Any], cand: Candidate) -> None:
        """Stops, integrity, then the CAS commit of a checked candidate (main thread)."""
        row = job["row"]
        pending = self._busy_commits()
        if self.full_stop() or self.card_stopped(card.id) or self._stopping.is_set():
            pending.pop(card.repo_id, None)
            self._release(card)
            self.set_card_state(
                card, CardState.QUEUED, expect=CardState.MERGING, reason="정지 중이라 병합을 미룸"
            )
            return
        problems = self._integrity_problems(card.repo_id)
        if problems:
            pending.pop(card.repo_id, None)
            self._release(card)
            self.merge_stopped[card.repo_id] = INTEGRITY_KO
            self.__dict__.setdefault("_integrity_checked", {})[card.repo_id] = self.now()
            with self.conn:
                self.emit(
                    events.Kind.INTEGRITY,
                    events.Level.HIGH,
                    subjects={"repo": card.repo_id, "card": card.id, "merge": row.id},
                    payload={"ok": False, "problems": problems[:20], "note": INTEGRITY_KO},
                )
                self.set_card_state(card, CardState.QUEUED, expect=CardState.MERGING, reason=INTEGRITY_KO)
            return
        if cand.empty:
            # DN-35: nothing to commit; the row and the card close as already in main.
            out = mergeq.close_in_main(
                self.conn, self.canonical(card.repo_id), merge_id=row.id, candidate=cand, now=self.now()
            )
        else:
            out = mergeq.commit_merge(
                self.conn, self.canonical(card.repo_id), merge_id=row.id, candidate=cand, now=self.now()
            )
        if out.kind is OutcomeKind.BUSY:
            # Nothing was written: keep the slot and the checked candidate and only retry the
            # commit; _commit_locked still requeues the card if main moved meanwhile.
            n = pending[card.repo_id][3] + 1 if card.repo_id in pending else 1
            delay = min(BUSY_RETRY_MAX_S, BUSY_RETRY_S * 2 ** (n - 1))
            pending[card.repo_id] = (job, cand, self.now() + delay, n)
            self.waiting_reason[card.id] = out.reason_ko or LOCK_BUSY_KO
            return
        pending.pop(card.repo_id, None)
        self.waiting_reason.pop(card.id, None)
        self._release(card)
        if out.kind is OutcomeKind.MERGED:
            self._after_merged(card)
        elif out.kind is OutcomeKind.GIT_ERROR:
            # main did not move but git failed (e.g. a stale ref lock): mergeq already put the
            # row and the card back to QUEUED. The repository's fault: its queue stops.
            self._stop_merges_git(card, row, cand, out.reason_ko or "병합 중 git 오류")
        # REQUEUED: mergeq put the row and the card back to QUEUED; the next tick rebuilds.

    def _merge_lock_busy(self, card: Card) -> None:
        """The repository lock stayed busy (other git work held it): not the card's fault and
        not an infra failure; back to QUEUED, the row stays queued (§5 timeout_infra)."""
        self._release(card)
        self.set_card_state(
            card, CardState.QUEUED, expect=CardState.MERGING, reason=LOCK_BUSY_KO, level=events.Level.INFO
        )

    def _merge_failed(
        self,
        card: Card,
        row: store.MergeRecord,
        reason: str,
        *,
        hold: bool = False,
        strike: bool = False,
        verdict_id: str | None = None,
        hold_kind: HoldKind | None = None,
    ) -> None:
        """The merge row fails; the card is held, struck or sent back to READY. ``hold_kind``
        is stored with a hold (``hold_one``, DB schema 3)."""
        self._release(card)
        if strike and card.spec.end_to_end:
            # P1a-DEFAULT: the goal's end-to-end card cannot be reworked: its pin is immutable
            # and main already holds every build, so a new test attempt fails its red check.
            # Hold it for the person (like record_conflict) instead of a strike back to READY.
            hold, strike, hold_kind = True, False, HoldKind.CARD_PROBLEM
            reason = f"{reason}. {E2E_HOLD_KO}"
        # One transaction: the FAILED row and the card's hold / strike land together, so a
        # crash in between never sends the card back to READY without them (§2.1).
        with self.conn:
            store.set_merge_status(self.conn, row.id, MergeStatus.FAILED, reason=reason_short(reason))
            if hold:
                self.hold_one(card, reason, level=events.Level.HIGH, kind=hold_kind)
            elif strike:
                self._clear_judge_state(card.id)
                self.strike(card, reason, verdict_id=verdict_id)
            else:
                self.set_card_state(card, CardState.READY, reason=reason)

    def _merge_infra(self, card: Card, row: store.MergeRecord, reason: str) -> None:
        """Not the card's fault: back to QUEUED after a backoff (``infra_backoff``, the
        attempt path's); MERGE_INFRA_HOLD_AFTER in a row hold it."""
        self._release(card)
        with self.conn:
            n = int(store.kv_get(self.conn, kv_infra(card.id), 0) or 0) + 1
            if n >= MERGE_INFRA_HOLD_AFTER:
                self.reset_infra(card.id)
                self._merge_failed(
                    card, row, f"인프라 반복 실패: {reason}", hold=True, hold_kind=HoldKind.INFRA
                )
                return
            store.kv_set(self.conn, kv_infra(card.id), n, now=self.now())
            self.set_card_state(
                card, CardState.QUEUED, expect=CardState.MERGING, reason=reason, level=events.Level.WARN
            )
        self.infra_backoff(card.id, n)

    def _conflict_handoff(self, card: Card, job: dict[str, Any], reason: str) -> None:
        """The handoff of a card sent back to rework by a merge conflict (DN-31): what
        conflicted, the tree the PASS judged and the attempt's own diff of those paths. An
        earlier verdict or check report does not ride along; a live conditional fix list
        does."""
        prev = store.kv_get(self.conn, kv_handoff(card.id))
        extra: dict[str, Any] = {}
        if isinstance(prev, dict) and prev.get(handoff.HANDOFF_FIX_LIST):
            extra[handoff.HANDOFF_FIX_LIST] = prev[handoff.HANDOFF_FIX_LIST]
        att = job["att"]
        facts = job.get("conflict") or {"paths": [], "judged_tree": att.result_tree, "diff": ""}
        extra[handoff.HANDOFF_MERGE_CONFLICT] = facts
        self.save_handoff(
            card,
            head_sha=self.wip_head(self.canonical(card.repo_id), att.id),
            outcome="merge_conflict",
            reason=reason,
            extra=extra,
        )

    def _after_merged(self, card: Card) -> None:
        """Strikes reset when this card answers them (``reset_strikes_for``, DN-30); retry
        state and stale handoff facts go; a test card whose build cards all merged is
        MERGED too; goal DONE."""
        now = self.now()
        self._git_stops().pop(card.repo_id, None)  # main moved: git works again
        with self.conn:
            self.reset_strikes_for(card)
            store.kv_set(self.conn, kv_infra(card.id), 0, now=now)
        self.forget_retry(card.id)
        self.drop_stale_handoff(card.id)
        self._clear_judge_state(card.id)
        repo_cards = store.list_cards(self.conn, repo_id=card.repo_id)
        if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
            tcard = next((c for c in repo_cards if c.id == card.spec.acceptance.card), None)
            if tcard is not None:
                self._promote_test_card(tcard, repo_cards)
        self._check_goal_done(card.goal_id)

    def _promote_test_card(self, tcard: Card, repo_cards: list[Card]) -> None:
        """A pinned non-e2e test card is MERGED once every build card using it merged."""
        if tcard.spec.end_to_end or tcard.state is not CardState.PINNED:
            return
        builds = build_cards_of(tcard, repo_cards)
        if builds and all(b.state is CardState.MERGED for b in builds):
            self.set_card_state(
                tcard,
                CardState.MERGED,
                expect=CardState.PINNED,
                reason="수락 테스트가 구현과 함께 병합됨",
            )

    def _check_goal_done(self, goal_id: str) -> None:
        goal = store.get_goal(self.conn, goal_id)
        if goal is None or goal.state is not GoalState.ACTIVE:
            return
        cards = [
            c for c in store.list_cards(self.conn, goal_id=goal_id) if c.state is not CardState.CANCELLED
        ]
        if not cards or any(c.state is not CardState.MERGED for c in cards):
            return
        with self.conn:
            store.set_goal_state(self.conn, goal_id, GoalState.DONE, now=self.now())
            self.emit(
                events.Kind.GOAL_STATE,
                events.Level.INFO,
                subjects={"goal": goal_id, "repo": goal.repo_id},
                payload={"state": GoalState.DONE.value, "cards": len(cards)},
            )
        self.request_source_compare(goal.repo_id)  # DN-09: show how to fetch the result


def reason_short(text: str) -> str:
    return text[:300]


def _whole_text(canonical: Canonical, blob: str) -> str | None:
    """A blob's whole text, or None when it is binary or cut at the size limit."""
    bt = canonical.blob_text(blob)
    return None if bt.truncated or bt.binary else bt.text
