"""Human ops on the main thread (DESIGN §19.3, §11.2, §19.2; protocol in ``orch.human.protocol``).

The server has validated the arguments and, for ``policy_apply`` and
``unhold``, interpretation H. ``resume`` lifting a stop and ``offering_enable``
of an offering turned off after a leak answer IDENTITY_REQUIRED here without
side effects; the server then issues a challenge (P1a-DEFAULT in protocol).
Results hold manager ids, counts and manager-written text only.
"""

from __future__ import annotations

import contextlib
import dataclasses
import json
import os
import shutil
import threading
from pathlib import Path
from typing import Any

from orch import cards as cards_mod
from orch import events, ids
from orch.adapters.agy import HARNESS as AGY_HARNESS
from orch.control import snapshot as control_snapshot
from orch.control.schema import ControlError
from orch.human import render
from orch.human.protocol import ErrorCode, Op, Request, Response, fail, ok
from orch.human.render import PAUSE_KV_KEY
from orch.human.server import PeerContext
from orch.manager.repos import (
    DEFAULT_FULL_TEST,
    MAIN_BRANCH,
    MAIN_REF,
    criterion_to_json,
    insert_lineage,
    kv_full_test,
    kv_infra,
    kv_integrity,
    private_root_clash,
    source_repo_path,
)
from orch.manager.schedule import LEAK_DISABLED_REASON
from orch.manager.setup_checks import TOKEN_KIND
from orch.model import CardState, Goal, GoalState, HoldKind, MergeStatus, Repo
from orch.store import repo as store

#: P1a-DEFAULT: `orch log attempt` shows this many last lines of the attempt's event log.
LOG_LINES = 200
#: P1a-DEFAULT: `orch policy diff` text is cut here (the CLI prints it whole).
DIFF_MAX = 100_000
CRED_READ_FAILED = "자격증명을 읽지 못했습니다"
#: DN-37: a repository may neither hold nor sit inside orch's private roots (§9.3).
PRIVATE_ROOT_REPO_KO = "orch의 설정·상태 폴더를 품거나 그 안에 있는 저장소는 등록하지 않습니다"
TERMINAL = (CardState.MERGED, CardState.CANCELLED)
FORCE_NOTE_KO = "바뀐 것 없이 강제로 풀려면 왜 그런지 --note로 적어 주세요"


def _unchanged_ko(unchanged: list[tuple[Any, str | None]]) -> str:
    """DN-02: why an unhold of an unchanged card-problem hold is refused, and what to do."""
    card, reason = unchanged[0]
    more = f" 외 {len(unchanged) - 1}장" if len(unchanged) > 1 else ""
    why = f"({reason[:120]})" if reason else ""
    return (
        f"{card.id}{more}은 카드 문제로 보류됐고{why} 그 뒤 카드, main, 제어 설정, 수락 테스트 고정, "
        "R2 이미지 가운데 바뀐 것이 없어 다시 해도 같은 이유로 보류됩니다. 카드를 고쳐야 하면 "
        f"목표를 취소하고(orch goal cancel {card.goal_id}) 고친 카드로 다시 넣거나, 원인이 된 설정이나 "
        "main을 고친 뒤 푸세요. R2 이미지를 다시 만들었다면 지금 준비 확인을 다시 하니 잠시 뒤 다시 푸세요. "
        "그래도 그대로 다시 하려면 --force와 --note를 함께 주세요"
    )


#: P1a-DEFAULT: goal_add waits this long for a new repository's import, which runs on a
#: worker thread (§2.1: git calls stay off the command thread), then answers "pending"
#: so the answer stays inside the ~5 s budget (§19.3) and the main loop keeps ticking.
IMPORT_WAIT_S = 2.0
IMPORT_FAILED_KO = f"저장소를 등록하지 못했습니다 ({MAIN_BRANCH} 브랜치가 있어야 합니다)"


def _kv_hold_lineages(card_id: str) -> str:
    """Held lineages a card overlapped at intake, which held it (§3.1, cards.intake)."""
    return f"card:{card_id}:hold_lineages"


@dataclasses.dataclass(eq=False)
class _RepoImport:
    """A new repository being imported on a worker thread (main-thread bookkeeping)."""

    repo_id: str
    source: str
    canonical_path: str
    done: threading.Event = dataclasses.field(default_factory=threading.Event)
    baseline: dict[str, Any] | None = None
    error: str | None = None
    #: Goals answered "pending" while the import ran: (goal id, prompt, milestone).
    goals: list[tuple[str, str, str | None]] = dataclasses.field(default_factory=list)
    finished: bool = False


class OpsMixin:
    def run_op(self, req: Request, ctx: PeerContext) -> Response:
        handler = {
            Op.STATUS: self._op_top,
            Op.TOP: self._op_top,
            Op.EVENTS: self._op_events,
            Op.LOG_ATTEMPT: self._op_log_attempt,
            Op.GOAL_ADD: self._op_goal_add,
            Op.GOAL_LIST: self._op_goal_list,
            Op.GOAL_SHOW: self._op_goal_show,
            Op.GOAL_CANCEL: self._op_goal_cancel,
            Op.CARD_ADD: self._op_card_add,
            Op.POLICY_DIFF: self._op_policy_diff,
            Op.POLICY_APPLY: self._op_policy_apply,
            Op.PAUSE: self._op_pause,
            Op.STOP: self._op_stop,
            Op.RESUME: self._op_resume,
            Op.UNHOLD: self._op_unhold,
            Op.CRED_ADD: self._op_cred_add,
            Op.OFFERING_ENABLE: self._op_offering_enable,
            Op.OFFERING_DISABLE: self._op_offering_disable,
        }[req.op]
        return handler(req, ctx)

    # ------------------------------------------------------------------ views

    def top_view(self) -> render.TopView:
        return render.load_top_view(
            self.conn,
            now=self.now(),
            places=self.places.views(),
            unapplied_control=self._unapplied_control(),
            judge_waiting=dict(self.judge_waiting),
        )

    def _unapplied_control(self) -> bool | None:
        return self._unapplied_control_from(self.conn)

    def _unapplied_control_from(self, conn: Any) -> bool | None:
        """The control files on disk differ from the applied snapshot (§19.2). None: unknown."""
        try:
            bundle = control_snapshot.read_bundle(self.paths.control)
        except Exception:
            return None
        if bundle.errors:
            return True
        snap = store.latest_policy_snapshot(conn)
        if snap is None:
            return bool(bundle.files)
        return control_snapshot.bundle_hash(bundle.files) != snap.hash

    def _op_top(self, req: Request, ctx: PeerContext) -> Response:
        return ok(req.id, {"view": self.top_view().to_dict()})

    def _op_events(self, req: Request, ctx: PeerContext) -> Response:
        a = req.args
        recs = events.list_events(
            self.conn, since_id=a.get("since_id"), level=a.get("level"), limit=a.get("limit") or 200
        )
        return ok(req.id, {"events": [dataclasses.asdict(r) for r in recs]})

    def _op_log_attempt(self, req: Request, ctx: PeerContext) -> Response:
        aid = req.args["attempt_id"]
        att = store.get_attempt(self.conn, aid)
        if att is None:
            return fail(req.id, ErrorCode.NOT_FOUND, f"시도 {aid}가 없습니다")
        lines: list[str] = []
        path = self.paths.attempt_dir(aid) / "events.jsonl"
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            with os.fdopen(fd, encoding="utf-8", errors="replace") as f:
                lines = [ln.rstrip("\n") for ln in f.readlines()[-LOG_LINES:]]
        except OSError:
            lines = []
        info = {
            "id": att.id,
            "card_id": att.card_id,
            "offering_id": att.offering_id,
            "host_id": att.host_id,
            "started_at": att.started_at,
            "ended_at": att.ended_at,
            "outcome": att.outcome.value if att.outcome is not None else None,
            "reason": att.reason,
            "counts_as_failure": att.counts_as_failure,
        }
        head = json.dumps(info, ensure_ascii=False, sort_keys=True)
        text = "\n".join([head, *lines]) if lines else head + "\n(이벤트 기록이 없습니다)"
        return ok(req.id, {"attempt_id": aid, "attempt": info, "lines": lines, "text": text})

    # ------------------------------------------------------------------ goals

    def _op_goal_add(self, req: Request, ctx: PeerContext) -> Response:
        """A goal on a registered repo is DB work only. A new repo is imported on a worker
        thread (§2.1); the answer waits at most IMPORT_WAIT_S for it, else it is "pending"
        and the goal is written when the import ends (no BUSY answer for work that goes on).
        The repo is named by its folder or its id (§19.3 `<repo-path-or-id>`)."""
        a = req.args
        imports = self._repo_imports()
        repo: Repo | None = None
        imp: _RepoImport | None = None
        if ids.is_id(a["repo"], ids.Kind.REPO):
            repo = store.get_repo(self.conn, a["repo"])
            if repo is None:
                imp = next((i for i in imports.values() if i.repo_id == a["repo"]), None)
                if imp is None:
                    return fail(req.id, ErrorCode.NOT_FOUND, "그런 저장소가 없습니다")
        else:
            source = source_repo_path(a["repo"])
            if source is None:
                return fail(req.id, ErrorCode.BAD_REQUEST, "git 작업 폴더가 아닙니다")
            if private_root_clash(source, self.paths):
                return fail(req.id, ErrorCode.REFUSED, PRIVATE_ROOT_REPO_KO)
            repo = store.repo_by_source_path(self.conn, str(source))
            if repo is None:
                imp = imports.get(str(source)) or self._start_import(source)
        if repo is None:
            assert imp is not None
            imp.done.wait(IMPORT_WAIT_S)
            if not imp.done.is_set():
                gid = store.next_id(self.conn, ids.Kind.GOAL)
                imp.goals.append((gid, a["prompt"], a.get("milestone")))
                # "importing" is not a goal state: the goal row is written when the import ends.
                return ok(
                    req.id, {"goal_id": gid, "repo_id": imp.repo_id, "state": "importing", "pending": True}
                )
            self._finish_import(imp)
            repo = store.get_repo(self.conn, imp.repo_id)
            if repo is None:
                return fail(req.id, ErrorCode.BAD_REQUEST, IMPORT_FAILED_KO)
        # P1a-DEFAULT: a registered repo is not fetched again here. Its main is the
        # canonical's own (§2.1) and refs/remotes/source/* is read only at registration.
        with self.conn:
            gid = self._insert_goal(repo.id, a["prompt"], a.get("milestone"))
        if imp is None:  # DN-09: a registered repo's source may have moved on since
            self.request_source_compare(repo.id)
        return ok(req.id, {"goal_id": gid, "repo_id": repo.id, "state": GoalState.NEEDS_CARDS.value})

    def _insert_goal(self, repo_id: str, prompt: str, milestone: str | None, gid: str | None = None) -> str:
        """Inside the caller's ``with conn:``."""
        now = self.now()
        gid = gid or store.next_id(self.conn, ids.Kind.GOAL)
        store.insert_goal(
            self.conn,
            Goal(id=gid, repo_id=repo_id, prompt=prompt, state=GoalState.NEEDS_CARDS,
                 milestone=milestone, created_at=now),
            now=now,
        )  # fmt: skip
        self.emit(
            events.Kind.GOAL_ADDED,
            events.Level.INFO,
            subjects={"goal": gid, "repo": repo_id},
            payload={"state": GoalState.NEEDS_CARDS.value},
        )
        return gid

    def _repo_imports(self) -> dict[str, _RepoImport]:
        """Imports in progress by source path (main thread only)."""
        d = self.__dict__.get("_imports_by_source")
        if d is None:
            d = self.__dict__["_imports_by_source"] = {}
        return d

    def _failed_import_goals(self) -> dict[str, str]:
        """Goal id -> Korean reason, for goals answered "pending" whose import failed.
        P1a-DEFAULT: kept in memory only; after a manager restart such an id is unknown."""
        d = self.__dict__.get("_failed_import_goals_by_id")
        if d is None:
            d = self.__dict__["_failed_import_goals_by_id"] = {}
        return d

    def _start_import(self, source: Path) -> _RepoImport:
        """Reserve the repo id and import the source into a new canonical on a worker thread."""
        rid = store.next_id(self.conn, ids.Kind.REPO)
        canon_path = self.paths.canonical_repo(rid)
        if canon_path.exists():  # left by a registration that failed before
            shutil.rmtree(canon_path)
        imp = _RepoImport(repo_id=rid, source=str(source), canonical_path=str(canon_path))
        self._repo_imports()[imp.source] = imp
        git = self.canonicals.git

        def work() -> None:
            try:
                # ensure_canonical fetches the source once to create main; no second fetch.
                canonical = git.ensure_canonical(source, canon_path, MAIN_BRANCH)
                imp.baseline = canonical.integrity_baseline()
            except Exception as e:
                imp.error = repr(e)
            finally:
                imp.done.set()
                self.post(lambda: self._finish_import(imp))

        try:
            self.spawn(f"import-{rid}", work)
        except BaseException:
            self._repo_imports().pop(imp.source, None)
            raise
        return imp

    def _finish_import(self, imp: _RepoImport) -> None:
        """Main thread, once per import: write the repo and the goals that waited for it,
        or drop the canonical and tell why (events, goal show)."""
        if imp.finished or not imp.done.is_set():
            return
        imp.finished = True
        self._repo_imports().pop(imp.source, None)
        now = self.now()
        if imp.error is None:
            try:
                with self.conn:
                    store.insert_repo(
                        self.conn,
                        Repo(id=imp.repo_id, source_path=imp.source, canonical_path=imp.canonical_path,
                             default_branch=MAIN_BRANCH),
                        now=now,
                    )  # fmt: skip
                    store.kv_set(self.conn, kv_integrity(imp.repo_id), imp.baseline, now=now)
                    store.kv_set(
                        self.conn, kv_full_test(imp.repo_id), criterion_to_json(DEFAULT_FULL_TEST), now=now
                    )
                    for gid, prompt, milestone in imp.goals:
                        self._insert_goal(imp.repo_id, prompt, milestone, gid)
                return
            except Exception as e:  # the block rolled back: nothing of this import is kept
                imp.error = repr(e)
        self._log(f"repo import {imp.repo_id} failed: {imp.error}")
        with contextlib.suppress(OSError):
            shutil.rmtree(imp.canonical_path)
        failed = self._failed_import_goals()
        with self.conn:
            for gid, _, _ in imp.goals:
                failed[gid] = IMPORT_FAILED_KO
                self.emit(
                    events.Kind.GOAL_STATE,
                    events.Level.WARN,
                    subjects={"goal": gid},
                    payload={"state": GoalState.CANCELLED.value, "reason": IMPORT_FAILED_KO},
                )

    def _pending_goal(self, req: Request, gid: str) -> Response | None:
        """The answer for a goal id given out as "pending" (import running or failed)."""
        for imp in self._repo_imports().values():
            if any(g[0] == gid for g in imp.goals):
                return fail(
                    req.id,
                    ErrorCode.CONFLICT,
                    f"목표 {gid}의 저장소 {imp.repo_id}를 아직 가져오는 중입니다. 잠시 뒤 다시 하세요",
                )
        why = self._failed_import_goals().get(gid)
        if why is not None:
            return fail(req.id, ErrorCode.NOT_FOUND, f"목표 {gid}를 넣지 못했습니다: {why}")
        return None

    @staticmethod
    def _goal_dict(g: Goal) -> dict[str, Any]:
        return {
            "id": g.id,
            "repo_id": g.repo_id,
            "state": g.state.value,
            "milestone": g.milestone,
            "prompt": g.prompt,
        }

    def _op_goal_list(self, req: Request, ctx: PeerContext) -> Response:
        st = req.args.get("state")
        goals = store.list_goals(self.conn, states=[GoalState(st)] if st else None)
        return ok(req.id, {"goals": [self._goal_dict(g) for g in goals]})

    def _op_goal_show(self, req: Request, ctx: PeerContext) -> Response:
        goal = store.get_goal(self.conn, req.args["goal_id"])
        if goal is None:
            return self._pending_goal(req, req.args["goal_id"]) or fail(
                req.id, ErrorCode.NOT_FOUND, "그런 목표가 없습니다"
            )
        cards = [
            {
                "id": c.id,
                "state": c.state.value,
                "kind": c.spec.kind.value,
                "lineage_id": c.lineage_id,
                "title": c.spec.title,
                "slug": c.spec.slug,
                "hold_reason": c.hold_reason,
                "waiting": self.waiting_reason.get(c.id) or self.judge_waiting.get(c.id),
            }
            for c in store.list_cards(self.conn, goal_id=goal.id)
        ]
        return ok(req.id, {"goal": self._goal_dict(goal), "cards": cards})

    def _op_goal_cancel(self, req: Request, ctx: PeerContext) -> Response:
        from orch.manager.core import CANCEL

        goal = store.get_goal(self.conn, req.args["goal_id"])
        if goal is None:
            return self._pending_goal(req, req.args["goal_id"]) or fail(
                req.id, ErrorCode.NOT_FOUND, "그런 목표가 없습니다"
            )
        if goal.state in (GoalState.DONE, GoalState.CANCELLED):
            return fail(req.id, ErrorCode.CONFLICT, "이미 끝났거나 취소된 목표입니다")
        now = self.now()
        cancelled: list[str] = []
        with self.conn:
            for c in store.list_cards(self.conn, goal_id=goal.id):
                if c.state in TERMINAL:
                    continue
                store.set_card_state(self.conn, c.id, CardState.CANCELLED, now=now)
                cancelled.append(c.id)
            for row_card in cancelled:
                for m in store.list_queued_merges(self.conn, goal.repo_id):
                    if m.card_id == row_card:
                        store.set_merge_status(
                            self.conn, m.id, MergeStatus.FAILED, reason="목표 취소", now=now
                        )
            store.set_goal_state(self.conn, goal.id, GoalState.CANCELLED, now=now)
            self.emit(
                events.Kind.GOAL_STATE,
                events.Level.INFO,
                subjects={"goal": goal.id, "repo": goal.repo_id},
                payload={"state": GoalState.CANCELLED.value, "cards": len(cancelled)},
            )
        n = 0
        for ra in list(self.running.values()):
            if ra.card_id in cancelled and ra.stop_kind is None:
                ra.request_stop(CANCEL, "목표 취소")
                n += 1
        for cid in cancelled:
            self.judge_waiting.pop(cid, None)
            self.waiting_reason.pop(cid, None)
            self.forget_retry(cid)  # DN-07: its stored retry state goes with it
            # A running judge or R2 check of a cancelled card would only spend (§11.2).
            self.stop_side_jobs("card", cid, CANCEL, "목표 취소")
        return ok(req.id, {"goal_id": goal.id, "cards": len(cancelled), "attempts": n})

    # ------------------------------------------------------------------ cards

    def _op_card_add(self, req: Request, ctx: PeerContext) -> Response:
        goal = store.get_goal(self.conn, req.args["goal_id"])
        if goal is None:
            return self._pending_goal(req, req.args["goal_id"]) or fail(
                req.id, ErrorCode.NOT_FOUND, "그런 목표가 없습니다"
            )
        try:
            specs = cards_mod.parse_cards(req.args["cards_json"])
        except cards_mod.CardFileError as e:
            return fail(req.id, ErrorCode.BAD_REQUEST, _errors_ko(e.errors))
        now = self.now()
        lineages = [
            cards_mod.LineageInfo(id=lin.id, owns_paths=lin.owns_paths, test_ids=lin.test_ids, held=lin.held)
            for lin in store.list_lineages(self.conn, goal.repo_id)
        ]
        # DN-14: main's files, so a card that names a missing file is fixed while its
        # author is here. Unreadable: not checked (the check at start stays).
        try:
            canonical = self.canonical(goal.repo_id)
            base_paths: list[str] | None = list(canonical.ls_tree(canonical.tree_of(MAIN_REF)))
        except Exception as e:
            self._log(f"main tree of {goal.repo_id} not read at card add: {e!r}")
            base_paths = None
        with self.conn:
            result = cards_mod.intake(
                specs,
                goal=goal,
                existing_cards=store.list_cards(self.conn, repo_id=goal.repo_id),
                issue_id=lambda kind: store.next_id(self.conn, kind),
                lineages=lineages,
                now=now,
                base_paths=base_paths,
            )
            if not result.ok:
                return fail(req.id, ErrorCode.BAD_REQUEST, _errors_ko(result.errors))
            for lin in result.new_lineages:
                insert_lineage(
                    self.conn, lin.id, goal.repo_id, owns_paths=lin.owns_paths, test_ids=lin.test_ids, now=now
                )
            for acc in result.cards:
                if not acc.new_lineage:
                    spec = acc.card.spec
                    tids = spec.acceptance.test_ids if spec.acceptance is not None else ()
                    store.extend_lineage(
                        self.conn, acc.card.lineage_id, owns_paths=spec.owns_paths, test_ids=tids, now=now
                    )
            store.insert_cards(self.conn, [acc.card for acc in result.cards], now=now)
            for acc in result.cards:
                if acc.blocked_by_hold:
                    why = "보류된 계보와 겹침: " + ", ".join(acc.held_lineages)
                    store.hold_card(self.conn, acc.card.id, why, kind=HoldKind.OVERLAP, now=now)
                    # The card may have joined another lineage: unholding a lineage listed
                    # here releases it too (_op_unhold).
                    store.kv_set(self.conn, _kv_hold_lineages(acc.card.id), list(acc.held_lineages), now=now)
            self.emit(
                events.Kind.CARD_ADDED,
                events.Level.INFO,
                subjects={"goal": goal.id, "repo": goal.repo_id},
                payload={"cards": [acc.card.id for acc in result.cards]},
            )
            if goal.state is GoalState.NEEDS_CARDS:
                store.set_goal_state(self.conn, goal.id, GoalState.ACTIVE, now=now)
                self.emit(
                    events.Kind.GOAL_STATE,
                    events.Level.INFO,
                    subjects={"goal": goal.id, "repo": goal.repo_id},
                    payload={"state": GoalState.ACTIVE.value},
                )
        notes = [f"{acc.card.id}: {n}" for acc in result.cards for n in acc.notes_ko]
        notes += self.r2_runner_notes([acc.card for acc in result.cards])  # DN-19
        return ok(
            req.id,
            {
                "card_ids": [acc.card.id for acc in result.cards],
                "lineage_ids": sorted({acc.card.lineage_id for acc in result.cards}),
                "notes_ko": notes,
            },
        )

    # ------------------------------------------------------------------ policy

    def _plan(self) -> control_snapshot.ApplyPlan:
        return control_snapshot.prepare_apply(self.paths.control, store.latest_policy_snapshot(self.conn))

    def _op_policy_diff(self, req: Request, ctx: PeerContext) -> Response:
        try:
            plan = self._plan()
        except ControlError as e:
            return fail(
                req.id, ErrorCode.BAD_REQUEST, "제어 파일에 문제가 있습니다: " + "; ".join(e.errors)[:1500]
            )
        return ok(
            req.id,
            {
                "plan_hash": plan.hash,
                "changed": plan.changed,
                "diff": plan.diff_text[:DIFF_MAX],
                "ignored": list(plan.ignored),
                "r2_preflight": self.r2_preflight_lines(),  # DN-19
            },
        )

    def _op_policy_apply(self, req: Request, ctx: PeerContext) -> Response:
        try:
            plan = self._plan()
        except ControlError as e:
            return fail(
                req.id, ErrorCode.BAD_REQUEST, "제어 파일에 문제가 있습니다: " + "; ".join(e.errors)[:1500]
            )
        if plan.hash != req.args["plan_hash"]:
            return fail(
                req.id, ErrorCode.CONFLICT, "본 뒤에 제어 파일이 바뀌었습니다. orch policy diff를 다시 보세요"
            )
        if not plan.changed:
            # The to-dos say "policy apply" after a fix outside the control files (an image
            # rebuilt under the same tag, a plugin added): look at R2 again in any case.
            self.r2_apply_recheck()
            return ok(req.id, {"snapshot_id": None, "plan_hash": plan.hash, "changed": False})
        now = self.now()
        with self.conn:
            sid = store.insert_policy_snapshot(self.conn, plan.hash, plan.files, now=now)
            store.upsert_offerings(self.conn, plan.config.offerings(), now=now)
            store.upsert_hosts(
                self.conn, {h.id: dataclasses.asdict(h) for h in plan.config.hosts.values()}, now=now
            )
            self.emit(
                events.Kind.POLICY_APPLIED,
                events.Level.INFO,
                payload={"snapshot": sid, "hash": plan.hash[:16]},
            )
        self._load_config()
        self.r2_apply_recheck()  # DN-13: main's blocking baselines are measured again
        self.apply_policy_to_adapters()
        if any(o.harness == AGY_HARNESS for o in plan.config.offerings()):
            self.request_agy_login_check()  # owner decision 5: agy offerings may be new or back
        self.setup_after_policy_apply()  # DN-10, DN-11: claude_plan offerings may be new
        return ok(req.id, {"snapshot_id": sid, "plan_hash": plan.hash, "changed": True})

    def apply_policy_to_adapters(self) -> None:
        """Copy the applied policy into adapter checks that read their own copy (§19.2).

        ``AgyAdapter.precheck`` refuses a launch whose settings turn on ``useG1Credits``
        unless the adapter's ``allow_google_ai_credits`` is on, while schedule and judging
        set the per-launch value from the applied policy; without this copy every agy
        launch under ``allow_google_ai_credits = true`` is refused. No applied policy: off.
        Called after every config load (start in ``orch.manager.__main__``, policy apply).
        """
        cfg = self.config
        allow = bool(cfg is not None and cfg.policy.credits.allow_google_ai_credits)
        agy = self.adapters.get(AGY_HARNESS)
        if agy is not None and hasattr(agy, "allow_google_ai_credits"):
            agy.allow_google_ai_credits = allow

    # ------------------------------------------------------------------ pause, stop, resume

    def _op_pause(self, req: Request, ctx: PeerContext) -> Response:
        with self.conn:
            if not self.paused():
                store.kv_set(self.conn, PAUSE_KV_KEY, {"since": self.now()}, now=self.now())
                self.emit(events.Kind.PAUSED, events.Level.INFO)
        return ok(req.id, {"paused": True})

    def _op_stop(self, req: Request, ctx: PeerContext) -> Response:
        scope, target = req.args.get("scope", "all"), req.args.get("target")
        if scope == "all":
            return ok(req.id, {"attempts": self.apply_stop_all("사람이 멈춤")})
        if scope == "card" and store.get_card(self.conn, target) is None:
            return fail(req.id, ErrorCode.NOT_FOUND, "그런 카드가 없습니다")
        if scope == "offering" and store.get_offering(self.conn, target) is None:
            return fail(req.id, ErrorCode.NOT_FOUND, "그런 offering이 없습니다")
        st = store.StopScope(scope)
        with self.conn:
            store.add_stop(self.conn, st, target, now=self.now())
            self.emit(
                events.Kind.STOPPED, events.Level.WARN, subjects={"scope": scope}, payload={"target": target}
            )
        return ok(req.id, {"attempts": self.stop_running(scope, target)})

    def _op_resume(self, req: Request, ctx: PeerContext) -> Response:
        """Scope all lifts the full stop, the stop-request file and the pause only.

        P1a-DEFAULT (§11.2, §18.1): a card, offering or vendor stop is lifted only with
        its own target (its own '지금 할 일' item), so un-pausing never lifts it unseen.
        """
        scope, target = req.args.get("scope", "all"), req.args.get("target")
        stops = self.stops()
        partial = [s for s in stops if s.scope is not store.StopScope.ALL]
        if scope == "all":
            full = [s for s in stops if s.scope is store.StopScope.ALL]
            lifting = bool(full) or self.stop_file_present()
        else:
            lifting = any(s.scope.value == scope and s.target == target for s in stops)
        if lifting and not ctx.identity_verified:
            return fail(req.id, ErrorCode.IDENTITY_REQUIRED, "정지를 풀려면 본인 확인이 필요합니다")
        now = self.now()
        lifted = 0
        with self.conn:
            if scope == "all":
                for s in full:
                    lifted += store.clear_stop(self.conn, s.scope, s.target, now=now)
                if self.paused():
                    store.kv_set(self.conn, PAUSE_KV_KEY, None, now=now)
                with contextlib.suppress(FileNotFoundError):
                    os.unlink(self.paths.stop_request)
                woken = [
                    c
                    for c in store.list_cards(self.conn, states=[CardState.STOPPED])
                    if not self.card_stopped(c.id, partial) and not self.card_stop_waiting(c.id)
                ]
            else:
                lifted = store.clear_stop(self.conn, store.StopScope(scope), target, now=now)
                woken = []
                if scope == "card":
                    c = store.get_card(self.conn, target)
                    woken = (
                        [c]
                        if c is not None and c.state is CardState.STOPPED and not self.card_stop_waiting(c.id)
                        else []
                    )
            for c in woken:
                store.set_card_state(self.conn, c.id, CardState.WAITING, expect=CardState.STOPPED, now=now)
            self.emit(
                events.Kind.RESUMED,
                events.Level.INFO,
                subjects={"scope": scope},
                payload={"target": target, "lifted": lifted, "cards": len(woken)},
            )
        kept = len(partial) if scope == "all" else 0
        return ok(req.id, {"lifted": lifted, "cards": len(woken), "kept": kept})

    def _op_unhold(self, req: Request, ctx: PeerContext) -> Response:
        target = req.args["target"]
        now = self.now()
        kind = ids.parse_id(target)[0]
        with self.conn:
            if kind is ids.Kind.LINEAGE:
                lin = store.get_lineage(self.conn, target)
                if lin is None:
                    return fail(req.id, ErrorCode.NOT_FOUND, "그런 계보가 없습니다")
                lineage_id = lin.id
                held = [
                    c for c in store.list_cards(self.conn, lineage_id=lin.id) if c.state is CardState.HELD
                ]
                held += self._held_by_overlap(lin.id, lin.repo_id)
            else:
                card = store.get_card(self.conn, target)
                if card is None:
                    return fail(req.id, ErrorCode.NOT_FOUND, "그런 카드가 없습니다")
                lineage_id = card.lineage_id
                held = [card] if card.state is CardState.HELD else []
            force = req.args.get("force") is True
            if force and not req.args.get("note"):
                return fail(req.id, ErrorCode.BAD_REQUEST, FORCE_NOTE_KO)
            unchanged = [] if force else self._unchanged_card_problems(held)
            if unchanged:
                # DN-02: an image rebuilt under the same tag shows only in a readiness
                # check's image id: check every place again now, so a retry sees it.
                for st in self._r2_states().values():
                    st.recheck = True
                return fail(req.id, ErrorCode.CONFLICT, _unchanged_ko(unchanged))
            lin = store.get_lineage(self.conn, lineage_id)
            if lin is not None and lin.held:
                # P1a-DEFAULT: unholding a card also lifts its lineage's hold (strikes restart).
                store.unhold_lineage(self.conn, lineage_id, now=now)
            elif lin is not None:
                store.reset_strikes(self.conn, lineage_id, now=now)
            released = []
            for c in held:
                if store.unhold_card(self.conn, c.id, now=now):
                    store.kv_set(self.conn, kv_infra(c.id), 0, now=now)
                    if store.kv_get(self.conn, _kv_hold_lineages(c.id)) is not None:
                        store.kv_set(self.conn, _kv_hold_lineages(c.id), None, now=now)
                    released.append(c.id)
            payload: dict[str, Any] = {"cards": released, "note": req.args.get("note")}
            if force:
                payload["force"] = True
            self.emit(
                events.Kind.UNHELD,
                events.Level.WARN if force else events.Level.INFO,
                subjects={"lineage": lineage_id, "card": target if kind is ids.Kind.CARD else None},
                payload=payload,
            )
        return ok(req.id, {"target": target, "cards": released})

    def _unchanged_card_problems(self, held: list[Any]) -> list[tuple[Any, str | None]]:
        """DN-02 (owner 2026-12-07): held cards whose card-problem hold would come back as
        it was: the card file, main, the applied control snapshot, the acceptance pin and
        the R2 images are what they were at the hold. A hold of another kind, or one
        recorded without a fingerprint (before DN-02), is never refused. A main that
        cannot be read counts as unchanged."""
        out: list[tuple[Any, str | None]] = []
        for c in held:
            h = store.card_hold(self.conn, c.id)
            if h is None or h.kind is not HoldKind.CARD_PROBLEM or h.fingerprint is None:
                continue
            now_fp = self.hold_fingerprint(c, base_tree=h.fingerprint.base_tree)
            if not h.fingerprint.changed(now_fp):
                out.append((c, h.reason))
        return out

    def _held_by_overlap(self, lineage_id: str, repo_id: str) -> list[Any]:
        """HELD cards of other lineages that were held at intake for overlapping this one
        (§3.1: they start once that hold is lifted), when no other lineage they overlapped,
        nor their own, is still held."""
        out = []
        for c in store.list_cards(self.conn, repo_id=repo_id, states=[CardState.HELD]):
            if c.lineage_id == lineage_id:
                continue
            blockers = store.kv_get(self.conn, _kv_hold_lineages(c.id)) or []
            if lineage_id not in blockers:
                continue
            others = [b for b in blockers if b != lineage_id] + [c.lineage_id]
            if any((lin := store.get_lineage(self.conn, b)) is not None and lin.held for b in others):
                continue
            out.append(c)
        return out

    # ------------------------------------------------------------------ credentials, offerings

    def _op_cred_add(self, req: Request, ctx: PeerContext) -> Response:
        """The token went to the keychain on the CLI side; offerings that could not read
        their credential are turned back on (P1a-DEFAULT), and so are claude_plan offerings
        an auth_invalid run turned off (DN-11). The time is kept in ``cred_meta`` with the
        issue date the person gave (default: now). ``only: issued_at``: just that date, for
        a token of unknown age (no token was added, nothing is turned on)."""
        now = self.now()
        kind = req.args["kind"]
        issued = req.args.get("issued_at")
        if issued is not None and issued > now + 86400:
            return fail(req.id, ErrorCode.BAD_REQUEST, "발급일이 앞날입니다")
        if req.args.get("only") == "issued_at":
            if issued is None:
                return fail(req.id, ErrorCode.BAD_REQUEST, "issued_at이 없습니다")
            store.set_cred_issued(self.conn, kind, float(issued), now=now)
            self._token_age_check()
            return ok(req.id, {"enabled": [], "issued_at": issued})
        token = kind == TOKEN_KIND
        enabled = []
        with self.conn:
            store.record_cred_added(self.conn, kind, issued_at=issued, now=now)
            for st in store.list_offerings(self.conn):
                reinsert = token and (st.disabled_reason or "").startswith(render.TOKEN_REINSERT_KO)
                if (
                    st.disabled
                    and (st.disabled_reason == CRED_READ_FAILED or reinsert)
                    and not self._leak_disabled(st.offering.id, st)
                ):
                    store.enable_offering(self.conn, st.offering.id, now=now)
                    enabled.append(st.offering.id)
            self.emit(
                events.Kind.CRED_ADDED,
                events.Level.INFO,
                payload={"kind": req.args["kind"], "name": req.args.get("name"), "enabled": enabled},
            )
        if token:  # DN-10: the item is there now; its value's shape is read once
            self.request_token_check(read_value=True)
            self._token_age_check()
        return ok(req.id, {"enabled": enabled})

    def _op_offering_enable(self, req: Request, ctx: PeerContext) -> Response:
        oid = req.args["offering_id"]
        st = store.get_offering(self.conn, oid)
        if st is None:
            return fail(req.id, ErrorCode.NOT_FOUND, "그런 offering이 없습니다")
        if self._leak_disabled(oid, st) and not ctx.identity_verified:
            return fail(req.id, ErrorCode.IDENTITY_REQUIRED, "유출로 꺼진 offering은 본인 확인 뒤 켭니다")
        refusal = self.token_enable_refusal_ko(st.offering)  # DN-10 (c)
        if refusal is not None:
            return fail(req.id, ErrorCode.REFUSED, refusal)
        with self.conn:
            store.enable_offering(self.conn, oid, now=self.now())
            self.emit(events.Kind.OFFERING_ENABLED, events.Level.INFO, subjects={"offering": oid})
        if st.offering.harness == AGY_HARNESS:
            self.request_agy_login_check()  # owner decision 5: an agy offering turned on
        return ok(req.id, {"offering_id": oid})

    def _op_offering_disable(self, req: Request, ctx: PeerContext) -> Response:
        oid = req.args["offering_id"]
        st = store.get_offering(self.conn, oid)
        if st is None:
            return fail(req.id, ErrorCode.NOT_FOUND, "그런 offering이 없습니다")
        if st.disabled and st.disabled_reason == LEAK_DISABLED_REASON:
            return ok(req.id, {"offering_id": oid})  # already off; the leak reason stays visible
        reason = req.args.get("reason") or "사람이 끔"
        with self.conn:
            store.disable_offering(self.conn, oid, reason, now=self.now())
            self.emit(
                events.Kind.OFFERING_DISABLED,
                events.Level.INFO,
                subjects={"offering": oid},
                payload={"reason": reason},
            )
        return ok(req.id, {"offering_id": oid})

    def _leak_disabled(self, oid: str, st: Any) -> bool:
        """The offering is off and was turned off after a credential leak, with no
        offering_enable since (§0 H: turning it back on needs identity).

        Sticky: a later disable (offering_disable, the router's auth_invalid or
        harness_drift, a setup failure) overwrites ``disabled_reason``, so the leak is
        also read from the event log: an offering_disabled event with the leak reason
        newer than the offering's last offering_enabled event.
        """
        if not st.disabled:
            return False
        if st.disabled_reason == LEAK_DISABLED_REASON:
            return True
        rows = self.conn.execute(
            "SELECT kind, subject_ids, payload FROM events WHERE kind IN (?, ?) ORDER BY n DESC",
            (events.Kind.OFFERING_DISABLED.value, events.Kind.OFFERING_ENABLED.value),
        )
        for kind, subjects, payload in rows:
            if json.loads(subjects).get("offering") != oid:
                continue
            if kind == events.Kind.OFFERING_ENABLED.value:
                return False
            if json.loads(payload).get("reason") == LEAK_DISABLED_REASON:
                return True
        return False


def _errors_ko(errors: Any) -> str:
    parts = []
    for e in list(errors)[:10]:
        where = f"{e.slug}: " if getattr(e, "slug", None) else ""
        parts.append(where + e.message_ko)
    return "카드 파일을 받을 수 없습니다: " + "; ".join(parts)
