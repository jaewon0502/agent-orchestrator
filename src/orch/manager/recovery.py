"""Start-up recovery after a crash or restart (DESIGN §2.1, §7.3, §9.1).

Runs once in ``Manager.start`` before the first tick, on the main thread:

1. Attempts still marked running: their process group is killed when it is
   still alive and still ours (the self-deadline wrapper's command line names
   the attempt's directory), the attempt ends ``superseded`` "관리 프로그램 재시작"
   (not counted, §5), the card goes back to READY (STOPPED under a stop), and
   the leftover worktree is removed. The wip ref keeps the work, and its last
   snapshot is the next attempt's resume seed and handoff (DN-15 part 1) when it
   holds a change and no §6.4 pattern finding. An attempt whose end mark was
   committed but not its end (DN-15 part 2) takes the done path from the mark:
   a change goes to CHECKING, a blocked one without a change is held, a counted
   failure is a strike; any other mark restarts as above.
   Judge CLIs recorded as running (``judging.KV_JUDGE_RUNS``) are killed the same
   way (their self-deadline wrapper names the judge's directory) and the judges'
   leftover directories are removed, before JUDGING cards are dispatched again, so
   a restart never runs a second judge next to an orphan (§2.1).
2. ``mergeq.recover`` settles merge rows left COMMITTING (two-phase record).
3. Cards caught between states: MERGING -> QUEUED (its row is queued again) or
   READY; RED_CHECK -> CHECKING. CHECKING and JUDGING are dispatched again by
   the loop. A pin ref the DB never recorded (the judge thread pinned, the
   main thread did not store it) is deleted, so the card can pin again.
4. Follow-ups of merges recorded MERGED whose ``_after_merged`` never ran: test
   cards whose builds all merged become MERGED, finished goals DONE.
5. The stop-request file, when present, becomes a recorded full stop.
"""

from __future__ import annotations

import contextlib
import os
import shutil
import signal
import stat
from collections.abc import Callable
from pathlib import Path
from typing import Any

from orch import acceptance, events, mergeq, peercheck, proc
from orch.attempt import snapshot_leaks
from orch.gitops import GitError, RepoLockTimeout
from orch.handoff import STATUS_BLOCKED
from orch.manager.repos import WIP_REF_PREFIX, kv_handoff
from orch.manager.schedule import kv_resume
from orch.model import TERMINAL_CARD_STATES, AttemptRecord, Card, CardKind, CardState, HoldKind
from orch.store import repo as store
from orch.types import Outcome

RESTART_REASON = "관리 프로그램 재시작"
#: P1a-DEFAULT: how long start-up recovery waits for a repository lock to drop an orphan pin ref.
ORPHAN_PIN_LOCK_S = 5.0


class RecoveryMixin:
    #: Seam: one process-table snapshot (tests may replace it).
    process_table: Callable[[], dict[int, peercheck.ProcRow]] = staticmethod(peercheck.process_table)

    def _recover(self) -> None:
        now = self.now()
        self._recover_retries(now)
        killed = self._recover_attempts(now)
        judges = self._recover_judges()
        actions = mergeq.recover(self.conn, self.canonicals.all(self.conn), now=now)
        for a in actions:
            if a.kind is mergeq.RecoveryKind.MERGED:
                card = store.get_card(self.conn, a.card_id)
                if card is not None:
                    self._after_merged(card)
        self._recover_cards(now)
        self._drop_orphan_pins()
        self._settle_merged()
        if killed or actions or judges:
            with self.conn:
                self.emit(
                    events.Kind.MANAGER_STARTED,
                    events.Level.WARN,
                    payload={
                        "recovered_attempts": killed,
                        "recovered_merges": [f"{a.merge_id}:{a.kind.value}" for a in actions][:20],
                        "recovered_judges": judges[:20],
                    },
                )
        self._check_stop_file()

    def _recover_retries(self, now: float) -> None:
        """DN-07: the retry memory and judge exclusions the last run wrote to ``card_retry``
        come back, cut to ``now`` (a backoff or an exclusion that ended is gone). A vendor
        that refused a card's content stays blocked for it (§5 policy_block). Rows of a
        missing, merged or cancelled card, and rows with nothing left, go."""
        for rec in store.list_card_retries(self.conn):
            card = store.get_card(self.conn, rec.card_id)
            live = rec.live(now)
            if card is None or card.state in TERMINAL_CARD_STATES or live.empty:
                with self.conn:
                    store.clear_card_retry(self.conn, rec.card_id)
                continue
            rs = self._retry_for(card.id)
            rs.blocked_vendors |= live.blocked_vendors
            rs.avoid |= live.avoid
            rs.not_before = max(rs.not_before, live.not_before)
            if live.judge_excluded:
                self.judge_excluded.setdefault(card.id, {}).update(live.judge_excluded)
            if live != rec:
                self._persist_retry(card.id)

    def _recover_attempts(self, now: float) -> list[str]:
        running = store.list_running_attempts(self.conn)
        if not running:
            return []
        table: dict[int, peercheck.ProcRow] | None = None
        try:
            alive = set(proc.live_pgids([a.pgid for a in running if a.pgid and a.pgid > 1]))
        except ValueError:
            alive = set()
        if alive:
            try:
                table = self.process_table()
            except Exception as e:
                self._log(f"process table unavailable during recovery: {e!r}")
        stopped_all = self.full_stop() or self.stop_file_present()
        stops = self.stops()
        out: list[str] = []
        for att in running:
            if att.pgid in alive:
                self._kill_orphan(att.id, att.pgid, table)
            card = store.get_card(self.conn, att.card_id)
            live = card is not None and card.state is CardState.RUNNING
            stopped = stopped_all or self.card_stopped(att.card_id, stops)
            mark = store.get_attempt_end_mark(self.conn, att.id) if live and not stopped else None
            if card is not None and mark is not None and self._recover_marked(card, att, mark, now):
                _remove_tree(self.paths.worktree(att.id))
                out.append(att.id)
                continue
            # Git reads before the transaction (DN-15 part 1).
            seed = self._restart_seed(card, att) if card is not None and live else None
            with self.conn:
                store.finish_attempt(
                    self.conn, att.id, outcome=Outcome.SUPERSEDED, reason=RESTART_REASON, ended_at=now
                )
                self.emit(
                    events.Kind.ATTEMPT_FINISHED,
                    events.Level.WARN,
                    subjects={"attempt": att.id, "card": att.card_id, "lineage": att.lineage_id},
                    payload={"outcome": Outcome.SUPERSEDED.value, "reason": RESTART_REASON, "counts": False},
                )
                card = store.get_card(self.conn, att.card_id)
                if card is not None and card.state is CardState.RUNNING:
                    if seed is not None:
                        self._save_restart_seed(card, att, seed, now)
                    target = CardState.STOPPED if stopped else CardState.READY
                    self.set_card_state(card, target, expect=CardState.RUNNING, reason=RESTART_REASON)
            _remove_tree(self.paths.worktree(att.id))
            out.append(att.id)
        return out

    def _restart_seed(self, card: Card, att: AttemptRecord) -> tuple[str, str] | None:
        """DN-15 part 1: (wip commit, tree) of the attempt's last collector snapshot when it
        holds a change from the attempt's start tree and no new §6.4 pattern finding (a
        snapshot taken while running was never scanned); None otherwise, also when git
        cannot tell (the restart then starts over, as before)."""
        try:
            canonical = self.canonical(card.repo_id)
            head = canonical.ref_value(WIP_REF_PREFIX + att.id)
            if head is None or not att.start_tree:
                return None
            tree = canonical.tree_of(head)
            if tree == canonical.tree_of(att.start_tree):
                return None
            leaks = snapshot_leaks(canonical, att.start_tree, tree)
        except Exception as e:
            self._log(f"wip snapshot of {att.id} not resumed after the restart: {e!r}")
            return None
        if leaks:
            # The excluded result is not carried on; the count only, never the text (§6.4).
            self._log(f"wip snapshot of {att.id} not resumed: {len(leaks)} leak finding(s)")
            return None
        return head, tree

    def _save_restart_seed(self, card: Card, att: AttemptRecord, seed: tuple[str, str], now: float) -> None:
        """Inside ``with conn``: the stop path's handoff and resume seed (§11.2), for a
        restart (DN-15 part 1). The next attempt starts from the snapshot while main has
        not moved (``_resume_seed``); the handoff names it either way."""
        head, tree = seed
        self.save_handoff(
            card,
            head_sha=head,
            outcome=Outcome.SUPERSEDED.value,
            reason=RESTART_REASON,
            extra={**self._carry_handoff(card), **self._attempt_facts(card.id, att.id)},
        )
        resume = {"attempt": att.id, "start_tree": att.start_tree, "tree": tree}
        store.kv_set(self.conn, kv_resume(card.id), resume, now=now)

    def _recover_marked(self, card: Card, att: AttemptRecord, mark: store.AttemptEndMark, now: float) -> bool:
        """DN-15 part 2: the attempt's end mark was committed, its end was not (a crash
        between the two transactions of ``_on_attempt_done``). P1a-DEFAULT: the done path
        is taken from the mark for a change to check (CHECKING; a blocked one is held after
        its checks, DN-17), a blocked attempt without a change (held) and a counted failure
        (a strike). False for any other mark (a leak, a stop, an infra outcome): the
        restart path then runs. The usage, router and breaker records of that attempt are
        lost with the crash."""
        if mark.leaked:
            return False
        check = mark.outcome is Outcome.SUCCEEDED and bool(mark.result_tree) and mark.changed
        blocked = mark.outcome is Outcome.SUCCEEDED and mark.worker_status == STATUS_BLOCKED
        if not (check or blocked or mark.counts_as_failure):
            return False
        try:
            head = self.wip_head(self.canonical(card.repo_id), att.id) if mark.result_tree else None
        except Exception:  # the handoff then names the earlier snapshot
            head = None
        reason = mark.reason or ""
        with self.conn:
            store.finish_attempt(
                self.conn,
                att.id,
                outcome=mark.outcome,
                reason=reason[:500],
                result_tree=mark.result_tree,
                counts_as_failure=mark.counts_as_failure,
                ended_at=now,
            )
            if mark.result_tree and store.kv_get(self.conn, kv_resume(card.id)) is not None:
                store.kv_set(self.conn, kv_resume(card.id), None, now=now)  # as _on_attempt_done
            self.emit(
                events.Kind.ATTEMPT_FINISHED,
                events.Level.WARN,
                subjects={"attempt": att.id, "card": att.card_id, "lineage": att.lineage_id},
                payload={
                    "outcome": mark.outcome.value,
                    "reason": reason[:300],
                    "counts": mark.counts_as_failure,
                    "recovered": True,
                },
            )
            if check:
                self.set_card_state(card, CardState.CHECKING, expect=CardState.RUNNING, reason=reason)
                return True
            if blocked:
                self.reset_infra(card.id)
                self.hold_one(card, f"blocked: {mark.blocked_reason}", kind=HoldKind.BLOCKED, attempt=att.id)
                return True
            prev = store.kv_get(self.conn, kv_handoff(card.id))
            self.save_handoff(
                card,
                head_sha=head or (prev.get("head_sha") if isinstance(prev, dict) else None),
                outcome=mark.outcome.value,
                reason=reason,
                extra=self._attempt_facts(card.id, att.id),
            )
            self.reset_infra(card.id)
            self.strike(card, reason, attempt_id=att.id)
        return True

    def _recover_judges(self) -> list[str]:
        """Judge CLIs of the previous run (§2.1): a group still alive and still ours is
        killed; the record and every leftover judge directory are removed. Returns the
        cards whose judge group was killed."""
        from orch.manager.judging import JUDGE_DIR_PREFIX, KV_JUDGE_RUNS

        runs = store.kv_get(self.conn, KV_JUDGE_RUNS)
        killed: list[str] = []
        if isinstance(runs, dict) and runs:
            recs = {
                cid: (r.get("pgid"), r.get("dir"))
                for cid, r in runs.items()
                if isinstance(r, dict) and type(r.get("pgid")) is int and r["pgid"] > 1
            }
            try:
                alive = set(proc.live_pgids([pgid for pgid, _ in recs.values()]))
            except ValueError:
                alive = set()
            table: dict[int, peercheck.ProcRow] | None = None
            if alive:
                try:
                    table = self.process_table()
                except Exception as e:
                    self._log(f"process table unavailable during recovery: {e!r}")
            for cid, (pgid, jdir) in recs.items():
                if pgid not in alive or not self._judge_dir_ok(jdir, JUDGE_DIR_PREFIX):
                    continue
                if self._kill_group_if_ours(f"judge of {cid}", pgid, (str(jdir),), table):
                    killed.append(cid)
            with self.conn:
                store.kv_set(self.conn, KV_JUDGE_RUNS, None, now=self.now())
        with contextlib.suppress(OSError):
            for d in self.tmp_dir.glob(JUDGE_DIR_PREFIX + "*"):
                _remove_tree(d)
        return killed

    def _judge_dir_ok(self, jdir: Any, prefix: str) -> bool:
        """A recorded judge directory: directly under the manager's tmp dir, judge-named."""
        if not isinstance(jdir, str):
            return False
        path = Path(jdir)
        return path.parent == self.tmp_dir and path.name.startswith(prefix)

    def _kill_orphan(self, attempt_id: str, pgid: int, table: dict[int, peercheck.ProcRow] | None) -> None:
        """SIGKILL a leftover group only when it is still this attempt's (pgids are reused)."""
        marks = (str(self.paths.attempt_dir(attempt_id)), str(self.paths.worktree(attempt_id)))
        self._kill_group_if_ours(attempt_id, pgid, marks, table)

    def _kill_group_if_ours(
        self, what: str, pgid: int, marks: tuple[str, ...], table: dict[int, peercheck.ProcRow] | None
    ) -> bool:
        """SIGKILL ``pgid`` only when one of its processes is ours (same uid) and names
        one of ``marks`` in its command line (pgids are reused)."""
        uid = os.getuid()
        ours = table is not None and any(
            row.pgid == pgid and row.uid == uid and any(m in row.args for m in marks)
            for row in table.values()
        )
        if not ours:
            self._log(f"recovery: group {pgid} of {what} not confirmed as ours; left alone")
            return False
        try:
            os.killpg(pgid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            return False
        return True

    def _recover_cards(self, now: float) -> None:
        for card in store.list_cards(self.conn, states=[CardState.MERGING]):
            queued = [m for m in store.list_queued_merges(self.conn, card.repo_id) if m.card_id == card.id]
            target = CardState.QUEUED if queued else CardState.READY
            self.set_card_state(card, target, expect=CardState.MERGING, reason=RESTART_REASON)
        for card in store.list_cards(self.conn, states=[CardState.RED_CHECK]):
            self.set_card_state(card, CardState.CHECKING, expect=CardState.RED_CHECK, reason=RESTART_REASON)
        # Queued rows of cards that are no longer QUEUED are dropped by the merge dispatch.

    def _drop_orphan_pins(self) -> None:
        """Delete ``refs/orch/acceptance/<id>`` of a test card whose pin the DB never recorded.

        The judge thread creates the ref before the main thread stores the verdict and
        ``acceptance_ref`` (§3.1). After a crash in between, the ref would make every
        later pin of that card fail (refs are created once, from "absent"). A recorded
        pin is never touched.
        """
        for card in store.list_cards(self.conn):
            if card.spec.kind is not CardKind.TEST or card.acceptance_ref:
                continue
            if card.state in (CardState.MERGED, CardState.CANCELLED):
                continue
            ref = acceptance.pin_ref(card.id)
            try:
                canonical = self.canonical(card.repo_id)
                with canonical.lock(timeout=ORPHAN_PIN_LOCK_S):
                    value = canonical.ref_value(ref)
                    if value is None:
                        continue
                    canonical.delete_ref(ref, expected_old=value)
            except (KeyError, GitError, RepoLockTimeout, OSError) as e:
                self._log(f"recovery: orphan pin of {card.id} not removed: {e!r}")
                continue
            self._log(f"recovery: removed unrecorded pin ref of {card.id} ({value})")


def _remove_tree(path: Path) -> None:
    """Remove a leftover worktree the worker may have made read-only (never follows links)."""
    try:
        st = os.lstat(path)
    except OSError:
        return
    if not stat.S_ISDIR(st.st_mode):
        with contextlib.suppress(OSError):
            os.unlink(path)
        return

    def onexc(func: Callable[..., Any], p: str, exc: BaseException) -> None:
        with contextlib.suppress(OSError):
            os.chmod(os.path.dirname(p), 0o700)
        with contextlib.suppress(OSError):
            if not stat.S_ISLNK(os.lstat(p).st_mode):
                os.chmod(p, 0o700)
        func(p)

    with contextlib.suppress(OSError):
        shutil.rmtree(path, onexc=onexc)
