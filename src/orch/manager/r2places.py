"""R2 places and stored check results on the manager side (code enforcement 2026-12-06).

- DN-19: a free readiness check per enabled docker host (``DockerFlow.preflight``) when
  the manager starts, after every policy apply and after an R2 problem. Until a place
  passed, no paid attempt starts (``r2_gate_ko``) and checks wait with the reason.
- DN-21: a per-place breaker. ``R2_DOWN_CARDS`` distinct cards with an R2 problem at one
  place within ``R2_DOWN_WINDOW_S``, a failed readiness check, or an image without the test
  runner take the place down: no R2 job goes there, cards wait with a reason and nothing
  is counted (no infra streak, no hold). The readiness check runs again with a backoff
  and the place is up again once it passes. Holds made before stay (the person unholds).
- DN-32: the first time an image id is used, ``protected.SHADOW_PROBE_SCRIPT`` measures its
  import-shadow names in one free R2 job; the place waits until then (no per-card hold).
- DN-13: clean check results by tree (``check_results``): the merge recheck reuses an
  unchanged PASS, full-test baselines outlive a restart, and main's baseline runs in R2
  before a paid attempt; a main whose tests cannot be collected, or whose runner is not in
  the image, blocks new attempts of that repository with a to-do for the person.
- DN-18: a build card's preview at its test card's red check is stored there too
  (``BUILD_PREVIEW``, ``preview_key``): a re-check of the same test attempt reuses it, and
  the pin holds a build card whose preview found a card problem.

The docker work runs on side threads; every DB write happens on the main thread.
Backends without ``preflight`` (test fakes, wrappers) count as checked: only the breaker
applies to them, and a place of theirs that is down lets one job through when its next
check is due (half-open).
"""

from __future__ import annotations

import hashlib
import re
import secrets
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

from orch import events, pipeline, protected
from orch.checks.criteria import DEFAULT_JUNIT_DIR, CommandPlan
from orch.checks.junit import CaseResult, CaseStatus, JUnitReport
from orch.control.schema import DOCKER_KINDS, HostConfig
from orch.manager.repos import MAIN_REF, criterion_from_json, criterion_to_json, kv_full_test, test_card_paths
from orch.model import Card, CardKind, CheckOutcome, CheckPurpose, DoneCriterion, NoticeKind, R2PreflightStage
from orch.runners import docker as dk
from orch.runners.base import R2Job
from orch.store import repo as store

#: P1a-DEFAULT (DN-21): this many distinct cards with an R2 problem at one place ...
R2_DOWN_CARDS = 2
#: ... within this window take the place down.
R2_DOWN_WINDOW_S = 15 * 60.0
#: P1a-DEFAULT: a place that is down is checked again after R2_PROBE_BASE_S * 2**n
#: (n: checks failed while down), at most R2_PROBE_CAP_S.
R2_PROBE_BASE_S = 60.0
R2_PROBE_CAP_S = 30 * 60.0
#: P1a-DEFAULT (DN-32): the shadow measurement is ~2000 short pytest runs in one job,
#: with limits of its own (no worker code runs in it).
SHADOW_PROBE_TIMEOUT_S = 2 * 3600.0
SHADOW_PROBE_MEMORY_MB = 1024
SHADOW_PROBE_CPUS = 1.0
SHADOW_PROBE_PIDS = 256
#: P1a-DEFAULT (DN-32): a failed measurement is tried again after R2_PROBE_BASE_S * 2**(n-1)
#: (at most R2_PROBE_CAP_S), this many times per image id; then not until a policy apply,
#: a restart or a new image id. The place waits meanwhile (its breaker is not touched).
SHADOW_PROBE_TRIES = 5
#: P1a-DEFAULT (DN-13): stored check results not confirmed for this long are dropped ...
CHECK_RESULT_MAX_AGE_S = 14 * 86400.0
#: ... looked at this often.
CHECK_PRUNE_EVERY_S = 3600.0
#: P1a-DEFAULT (DN-13): main's tree is looked at for a missing baseline this often per repo.
BASELINE_LOOK_S = 60.0
#: P1a-DEFAULT (DN-13): a baseline job that hit an R2 problem, was killed (memory cap,
#: signal) or raised is run again for the same main tree and place after
#: BASELINE_RETRY_BASE_S * 2**(n-1), at most BASELINE_RETRY_CAP_S.
BASELINE_RETRY_BASE_S = 5 * 60.0
BASELINE_RETRY_CAP_S = 4 * 3600.0
#: P1a-DEFAULT (DN-13): version of the check rules (nonexec, protected, static, shadow
#: names, the §8.1 stages) in every stored result's key. Bump it when those rules
#: change, so a result checked under older rules is never reused at a merge.
CHECK_RULES_VERSION = 1
#: P1a-DEFAULT (DN-18): version of the build preview's rules (``pipeline.preview_findings``)
#: in its stored results' key. Bump it when they change. 2: early-stop runs, pending
#: dependencies, the test card's own helpers, new top-level modules (review round).
PREVIEW_RULES_VERSION = 2

R2_CHECKING_KO = "R2 장소가 준비됐는지 확인하는 중입니다"
R2_MEASURING_KO = "새 R2 이미지에서 가져오기 가로채기 이름을 재는 중입니다"
R2_MEASURE_FAILED_KO = "R2 장소({host})의 이미지에서 가져오기 가로채기 이름을 재지 못했습니다: {why}"
R2_MEASURE_RETRY_KO = "자동으로 다시 재며({n}/{tries}번째 실패), 그동안 카드는 보류 없이 기다립니다"
R2_MEASURE_STOPPED_KO = (
    "{tries}번 실패해 다시 재지 않습니다. 이미지를 고쳐 다시 만든 뒤 policy apply 하면 다시 잽니다"
)
R2_DOWN_KO = "R2 장소({host})를 지금 쓸 수 없어 기다립니다: {reason}"
R2_PREFLIGHT_FAILED_KO = "R2 장소({host}) 준비 확인 실패({stage}): {detail}"
R2_EXE_MISSING_TODO_KO = (
    "R2 장소({host})의 이미지에 검사에 필요한 실행 파일이 없습니다: {detail}. "
    "r2_image에 넣어 다시 만든 뒤 policy apply 하세요 (그동안 카드는 보류 없이 기다립니다)"
)
R2_PLACE_DOWN_TODO_KO = (
    "R2 장소({host})가 내려갔습니다: {reason}. 자동으로 다시 확인하며, 그동안 카드는 보류 없이 기다립니다"
)
#: DN-21: what only this card's command needs is missing from the image (another card's
#: command, or a module ``-m`` loads): the card is held, the place stays up for the others.
R2_CARD_RUNNER_KO = (
    "R2 이미지에 이 카드의 검사 명령에 필요한 것이 없습니다: {detail}. 카드의 검사 명령을 바꾸거나 "
    "r2_image에 넣어 다시 만든 뒤, 준비 확인이 끝나면 푸세요"
)
BASELINE_BLOCKED_KO = (
    "저장소 {repo}의 main에서 전체 테스트({argv})를 R2가 {what}: {why}. 테스트 설정 addopts의 "
    "'-p 플러그인'이 R2 이미지에 없는지 보고, 이미지에 넣거나 설정에서 빼세요. main이 바뀌거나 "
    "policy apply 하면 다시 확인합니다"
)
_EXE_NAME = re.compile(re.escape(dk.EXE_MISSING_KO) + r": (\S+)")
_RUNNER_MISSING = (dk.EXE_MISSING_KO, dk.MODULE_MISSING_KO, dk.READER_MISSING_KO)


@dataclass
class PlaceRun:
    """Main-thread state of one docker host's readiness check (lost on restart: the
    manager checks every place again when it starts)."""

    host: HostConfig
    running: bool = False
    measuring: bool = False
    #: Last readiness check under this host config (None: not checked yet).
    ok: bool | None = None
    stage: str | None = None
    detail: str | None = None
    image_id: str | None = None
    tools: dict[str, bool] = field(default_factory=dict)
    #: Executables a check job found missing: the readiness check requires them too.
    heads: set[str] = field(default_factory=set)
    #: An R2 problem asked for a new readiness check.
    recheck: bool = False
    warned_root: bool = False
    #: DN-32: image id -> (failed measurements, not again before, why). A passing readiness
    #: check does not reset it (only a policy apply, a restart or a new image id do).
    shadow_fails: dict[str, tuple[int, float, str]] = field(default_factory=dict)


@dataclass(frozen=True)
class PlaceReady:
    ready: bool
    why_ko: str | None = None
    image_id: str | None = None
    shadow_names: tuple[str, ...] | None = None


def _has_preflight(backend: Any) -> bool:
    return callable(getattr(backend, "preflight", None))


def missing_runner(infra_error: str | None) -> tuple[bool, str | None]:
    """(the image lacks what a command needs, the executable's name when known)."""
    text = infra_error or ""
    if not any(k in text for k in _RUNNER_MISSING):
        return False, None
    m = _EXE_NAME.search(text)
    name = m.group(1) if m is not None and dk.TOOL_NAME.match(m.group(1)) else None
    return True, name


def place_parts(r2: pipeline.R2Plan) -> dict[str, Any]:
    """The place part of a check result's key: a result is reused only for the same
    host, image id, limits and measured shadow names (DN-13)."""
    shadows = None
    if r2.shadow_names is not None:
        shadows = hashlib.sha256("\n".join(sorted(r2.shadow_names)).encode("utf-8")).hexdigest()
    return {
        "host": r2.host_id,
        "image": r2.image,
        "image_id": r2.image_id,
        "memory_mb": r2.memory_mb,
        "cpus": r2.cpus,
        "pids": r2.pids_limit,
        "timeout_s": r2.timeout_s,
        "workdir": r2.workdir,
        "junit_dir": r2.junit_dir,
        "shadows": shadows,
    }


def check_key(
    card: Card,
    *,
    phase: str,
    base_tree: str,
    pin: Any,
    full_test: DoneCriterion | None,
    acc_paths: Sequence[str],
    goal_ids: Sequence[str],
    r2: pipeline.R2Plan,
) -> str:
    """``check_results.config_key`` of a card's §8.1 checks: everything besides the trees.
    A test card's attempt runs the red check, its merge the full checks: never the same."""
    return store.check_config_key(
        {
            "spec": store.card_spec_sha256(card.spec),
            "phase": phase if card.spec.kind is CardKind.TEST else "",
            "base_tree": base_tree,
            "pin": None
            if pin is None
            else {
                "commit": pin.commit,
                "tree": pin.tree,
                "paths": list(pin.paths),
                "hashes": dict(sorted(pin.file_hashes.items())),
            },
            "full_test": criterion_to_json(full_test) if full_test is not None else None,
            "acc_paths": list(acc_paths),
            "goal_ids": list(goal_ids),
            "place": place_parts(r2),
            "rules": CHECK_RULES_VERSION,
        }
    )


def preview_key(
    build: Card,
    test_card: Card,
    repo_cards: Sequence[Card],
    provided: Sequence[str],
    r2: pipeline.R2Plan,
    *,
    deps_pending: bool = False,
) -> str:
    """``check_results.config_key`` of a build card's preview at its test card's red check
    (DN-18): everything besides the test attempt's (start tree, result tree), which give
    the pin, the build's start tree and the red runs. ``others``: the sibling build cards'
    paths ``build_card_pin`` leaves out; ``provided``: the owns that make modules expected;
    ``deps_pending``: ``tests_min`` waits for a dependency the base lacks."""
    others = sorted(
        {
            g
            for b in repo_cards
            if b.id != build.id
            and b.spec.kind is CardKind.BUILD
            and b.spec.acceptance is not None
            and b.spec.acceptance.card == test_card.id
            for g in b.spec.acceptance.paths
        }
    )
    return store.check_config_key(
        {
            "purpose": CheckPurpose.BUILD_PREVIEW.value,
            "spec": store.card_spec_sha256(build.spec),
            "test_spec": store.card_spec_sha256(test_card.spec),
            "test_paths": list(test_card_paths(test_card, repo_cards)),
            "others": others,
            "provided": list(provided),
            "deps_pending": deps_pending,
            "place": place_parts(r2),
            "rules": CHECK_RULES_VERSION,
            "preview": PREVIEW_RULES_VERSION,
        }
    )


def preview_record(build: Card, res: pipeline.PreviewOutcome) -> dict[str, Any]:
    """``check_results.report`` of a build preview (DN-18): manager-written texts only."""
    return {
        "spec": store.card_spec_sha256(build.spec),
        "start_tree": res.start_tree,
        "placement": list(res.placement_ko),
        "card_problems": list(res.card_problems_ko),
        "expected_red": list(res.expected_red),
        "unknown": res.unknown_ko,
        "counts": dict(res.counts),
    }


def preview_from_record(build_id: str, rec: store.CheckResultRecord) -> pipeline.PreviewOutcome:
    """A stored build preview as the worker would have returned it (DN-18 reuse)."""
    r = rec.report

    def texts(name: str) -> tuple[str, ...]:
        v = r.get(name)
        return tuple(str(x) for x in v) if isinstance(v, list) else ()

    counts = r.get("counts")
    return pipeline.PreviewOutcome(
        build_id=build_id,
        start_tree=str(r["start_tree"]) if r.get("start_tree") else None,
        placement_ko=texts("placement"),
        card_problems_ko=texts("card_problems"),
        expected_red=texts("expected_red"),
        unknown_ko=str(r["unknown"]) if r.get("unknown") else None,
        counts={str(k): int(v) for k, v in counts.items()} if isinstance(counts, dict) else {},
    )


def preview_hold_reason(rec: store.CheckResultRecord | None, build: Card) -> str | None:
    """The card-problem text to hold ``build`` with at its test card's pin (DN-18), from its
    stored preview; None when there is nothing to hold for, or the card changed since."""
    if rec is None or rec.outcome not in (CheckOutcome.FAIL, CheckOutcome.NO_RUNNER):
        return None
    r = rec.report
    if r.get("placement") or r.get("spec") != store.card_spec_sha256(build.spec):
        return None
    problems = [str(x) for x in r.get("card_problems") or () if x]
    return "; ".join(problems) or None


def _baseline_key(r2: pipeline.R2Plan, full_test: DoneCriterion) -> str:
    return store.check_config_key(
        {"full_test": criterion_to_json(full_test), "place": place_parts(r2), "rules": CHECK_RULES_VERSION}
    )


def junit_to_json(r: JUnitReport) -> dict[str, Any]:
    """A baseline report for ``check_results`` (statuses only: messages stay out)."""
    return {
        "format": r.format,
        "cases": [[c.id, c.status.value, int(c.xfail), int(c.xpass_strict), int(c.retried)] for c in r.cases],
        "collection_errors": list(r.collection_errors),
        "deselected": r.deselected,
    }


def junit_from_json(d: Any) -> JUnitReport | None:
    try:
        cases = tuple(
            CaseResult(
                id=str(c[0]),
                status=CaseStatus(c[1]),
                xfail=bool(c[2]),
                xpass_strict=bool(c[3]),
                retried=bool(c[4]),
            )
            for c in d["cases"]
        )
        return JUnitReport(
            format=str(d["format"]),
            cases=cases,
            collection_errors=tuple(str(e) for e in d.get("collection_errors", ())),
            deselected=int(d.get("deselected", 0)),
        )
    except (KeyError, TypeError, ValueError, IndexError):
        return None


def _baseline_outcome(r: JUnitReport) -> CheckOutcome:
    if r.collection_errors:
        return CheckOutcome.COLLECT_ERROR
    if any(c.status in (CaseStatus.FAILED, CaseStatus.ERROR) for c in r.cases):
        return CheckOutcome.FAIL
    return CheckOutcome.PASS


class R2PlaceMixin:
    # ------------------------------------------------------------------ state

    def _r2_states(self) -> dict[str, PlaceRun]:
        return self.__dict__.setdefault("_r2_place_runs", {})

    def _baseline_blocks(self) -> dict[str, str]:
        """repo id -> why main's baseline blocks new attempts (DN-13). Main thread."""
        return self.__dict__.setdefault("_baseline_blocked", {})

    def r2_place_ready(self, host: HostConfig, backend: Any) -> PlaceReady:
        """May R2 jobs go to ``host`` now (DN-19, DN-21, DN-32)? Main thread."""
        rec = store.get_r2_place(self.conn, host.id)
        pf = _has_preflight(backend)
        if rec is not None and rec.down:
            half_open = not pf and rec.next_probe_at is not None and self.now() >= rec.next_probe_at
            if not half_open:
                return PlaceReady(False, R2_DOWN_KO.format(host=host.id, reason=rec.down_reason or "?"))
        if not pf:
            return PlaceReady(True)
        st = self._r2_states().get(host.id)
        if st is None or st.host != host or st.ok is None:
            return PlaceReady(False, R2_CHECKING_KO)
        if not st.ok:
            why = R2_PREFLIGHT_FAILED_KO.format(host=host.id, stage=st.stage, detail=st.detail)
            return PlaceReady(False, why[:300])
        img = store.get_r2_image(self.conn, st.image_id) if st.image_id else None
        if img is None or img.shadow_probed_at is None:
            failed = st.shadow_fails.get(st.image_id or "")
            if failed is not None:
                return PlaceReady(False, R2_MEASURE_FAILED_KO.format(host=host.id, why=failed[2])[:300])
            return PlaceReady(False, R2_MEASURING_KO)
        return PlaceReady(True, image_id=st.image_id, shadow_names=img.shadow_names)

    def r2_gate_ko(self, repo_id: str) -> str | None:
        """Why no paid attempt of this repository may start now (None: it may). DN-19: no
        R2 place is ready, so its result could not be checked; DN-13: main's own tests
        cannot be collected or run in R2."""
        if self.r2_plan() is None:
            return self.r2_wait_ko()
        return self._baseline_blocks().get(repo_id)

    # ------------------------------------------------------------------ tick

    def _r2_places_tick(self, now: float) -> None:
        """Readiness checks, breaker probes and image measurements that are due; main's
        baselines; the age limit of stored results. Free work: runs under a pause too."""
        if self.config is None or self._stopping.is_set() or self.full_stop():
            return
        states = self._r2_states()
        hosts = {h.id: h for h in self.config.hosts.values() if h.enabled and h.kind in DOCKER_KINDS}
        gone = [hid for hid, st in states.items() if hid not in hosts and not st.running and not st.measuring]
        for hid in gone:
            del states[hid]
        if hosts:
            self.r2_plan()  # builds the backends in the order r2_plan uses them
        for host in hosts.values():
            backend = self._r2_backends.get(host.id)
            if backend is None or not _has_preflight(backend):
                continue
            st = states.get(host.id)
            if st is None or st.host != host:
                if st is not None and (st.running or st.measuring):
                    continue  # the old config's check comes back first
                st = states[host.id] = PlaceRun(host=host)
            if st.running or st.measuring:
                continue
            rec = store.get_r2_place(self.conn, host.id)
            down = rec is not None and rec.down
            due = now >= ((rec.next_probe_at if rec else None) or 0.0)
            # A failed check is looked at again when due even if the breaker row was closed.
            if st.ok is None or st.recheck or ((down or st.ok is False) and due):
                self._spawn_preflight(host, backend, st)
            elif st.ok and not down and st.image_id:
                img = store.get_r2_image(self.conn, st.image_id)
                failed = st.shadow_fails.get(st.image_id)
                waits = failed is not None and (failed[0] >= SHADOW_PROBE_TRIES or now < failed[1])
                if (img is None or img.shadow_probed_at is None) and not waits:
                    self._spawn_shadow_probe(host, backend, st)
        if gone:
            self._sync_r2_notice()
        self._forget_old_places(hosts)
        self._baseline_tick(now)
        last = self.__dict__.get("_check_pruned_at")
        if last is None or now - last >= CHECK_PRUNE_EVERY_S:
            self.__dict__["_check_pruned_at"] = now
            store.prune_check_results(self.conn, older_than=now - CHECK_RESULT_MAX_AGE_S)

    def _forget_old_places(self, hosts: Mapping[str, HostConfig]) -> None:
        """A docker host removed or disabled in the config: its breaker row is closed and
        its to-dos go (only ``_r2_up`` clears them, and it never runs for such a host)."""
        for rec in store.list_r2_places(self.conn):
            if rec.host_id in hosts:
                continue
            keys = [
                store.notice_key(k, rec.host_id)
                for k in (NoticeKind.R2_PLACE_DOWN, NoticeKind.R2_EXE_MISSING)
            ]
            if not rec.down and all(store.get_notice(self.conn, k) is None for k in keys):
                continue
            with self.conn:
                if rec.down:
                    store.set_r2_up(self.conn, rec.host_id, now=self.now())
                for k in keys:
                    store.clear_notice(self.conn, k)
            self._log(f"R2 place {rec.host_id} left the config: its down state and to-dos cleared")

    def r2_apply_recheck(self) -> None:
        """A policy apply, changed or not, is the person's "fixed it, look again" (the to-dos
        say so): every place's readiness check and measurement run again, and main's
        baselines that blocked a repository are measured again (DN-13, DN-19, DN-32)."""
        for st in self._r2_states().values():
            st.recheck = True
            st.heads.clear()
            st.shadow_fails.clear()
        self.__dict__.setdefault("_baseline_due", {}).clear()
        self.__dict__.setdefault("_baseline_retry", {}).clear()
        with self.conn:
            store.drop_check_results(
                self.conn,
                purpose=CheckPurpose.BASELINE,
                outcomes=(CheckOutcome.COLLECT_ERROR, CheckOutcome.NO_RUNNER),
            )

    def _preflight_heads(self, st: PlaceRun) -> tuple[str, ...]:
        """Runner executables to look up: the ones jobs found missing, and each repo's
        full_test (python3 and pytest are always looked up)."""
        heads = set(st.heads) | self.__dict__.get("_r2_lookups", set())
        for repo in store.list_repos(self.conn):
            ft = criterion_from_json(store.kv_get(self.conn, kv_full_test(repo.id)))
            if ft is not None and ft.argv:
                heads.add(ft.argv[0])
        return tuple(sorted(h for h in heads if dk.TOOL_NAME.match(h)))

    def _spawn_preflight(self, host: HostConfig, backend: Any, st: PlaceRun) -> None:
        st.running, st.recheck = True, False
        heads = self._preflight_heads(st)
        image = host.r2_image or ""
        tmp = self.tmp_dir

        def job() -> None:
            res: dk.Preflight | None = None
            err: BaseException | None = None
            try:
                res = backend.preflight(image, heads=heads, tmp_dir=tmp)
            except Exception as e:
                err = e
            self.post(lambda: self._on_preflight(host.id, st, res, err))

        try:
            self.spawn(f"r2-preflight-{host.id}", job)
        except BaseException:
            st.running = False
            raise

    def _on_preflight(
        self, host_id: str, st: PlaceRun, res: dk.Preflight | None, err: BaseException | None
    ) -> None:
        st.running = False
        if self._r2_states().get(host_id) is not st:
            return  # the host's config changed meanwhile: its own check runs
        if res is None:
            self._log(f"R2 readiness check of {host_id} failed: {err!r}")
            res = dk.Preflight(ok=False, stage=dk.STAGE_DOCKER, detail_ko="준비 확인 중 관리 프로그램 오류")
        missing = sorted(h for h in st.heads if res.tools.get(h) is False)
        ok = res.ok and not missing
        stage = res.stage if not res.ok else (dk.STAGE_TOOLS if missing else None)
        detail = (
            res.detail_ko
            if not res.ok
            else (f"{dk.EXE_MISSING_KO}: {', '.join(missing)}" if missing else None)
        )
        was = st.ok
        st.ok, st.stage, st.detail = ok, stage, detail
        st.image_id, st.tools = res.image_id, dict(res.tools)
        now = self.now()
        try:
            stage_v = R2PreflightStage(stage) if stage else None
        except ValueError:
            stage_v = None
        with self.conn:
            store.record_r2_preflight(
                self.conn, host_id, ok=ok, image_id=res.image_id, stage=stage_v, detail=detail, now=now
            )
            if res.image_id and res.tools:
                store.set_image_tools(self.conn, res.image_id, res.tools, now=now)
            if was is not ok:
                self.emit(
                    events.Kind.R2_PREFLIGHT,
                    events.Level.INFO if ok else events.Level.WARN,
                    subjects={"host": host_id},
                    payload={"ok": ok, "stage": stage},
                )
            if res.ok and res.rootless is False and st.host.kind == "docker_remote" and not st.warned_root:
                # §17.1: a rootful daemon makes the ssh account root on the VM. Said, not gated.
                st.warned_root = True
                self.emit(
                    events.Kind.R2_PREFLIGHT,
                    events.Level.WARN,
                    subjects={"host": host_id},
                    payload={"ok": True, "stage": None, "rootless": False},
                )
            if ok:
                self._r2_up(host_id, now=now)
            else:
                self._r2_down(host_id, f"준비 확인 실패({stage}): {detail}", now=now)
        if not ok:
            self._log(f"R2 place {host_id} not ready ({stage}): {detail}")
        self._sync_r2_notice()

    def _sync_r2_notice(self) -> None:
        """One setup to-do while no checked place passed (DN-19). Docker not answering is
        a warning (it may just be off) and is checked again; other steps are high."""
        key = store.notice_key(NoticeKind.R2_PREFLIGHT)
        states = list(self._r2_states().values())
        failed = [st for st in states if st.ok is False]
        with self.conn:
            if failed and not any(st.ok for st in states):
                st = failed[0]
                text = R2_PREFLIGHT_FAILED_KO.format(host=st.host.id, stage=st.stage, detail=st.detail)
                store.set_notice(
                    self.conn,
                    key,
                    kind=NoticeKind.R2_PREFLIGHT,
                    text_ko=text,
                    level="warn" if st.stage in (dk.STAGE_DOCKER, dk.STAGE_SSH) else "high",
                    target_id=st.host.id,
                    now=self.now(),
                )
            else:
                store.clear_notice(self.conn, key)

    # ------------------------------------------------------------------ breaker (DN-21)

    def _r2_down(self, host_id: str, reason: str, *, now: float, todo: NoticeKind | None = None) -> None:
        """Open (or keep open) the place's breaker; inside the caller's transaction."""
        rec = store.get_r2_place(self.conn, host_id)
        n = rec.probe_n if rec is not None and rec.down else 0
        next_at = now + min(R2_PROBE_CAP_S, R2_PROBE_BASE_S * 2**n)
        if store.set_r2_down(self.conn, host_id, reason, next_probe_at=next_at, now=now):
            self.emit(
                events.Kind.R2_PLACE,
                events.Level.HIGH,
                subjects={"host": host_id},
                payload={"state": "down", "reason": reason[:300]},
            )
            self._log(f"R2 place {host_id} down: {reason}")
        if todo is NoticeKind.R2_EXE_MISSING:
            text = R2_EXE_MISSING_TODO_KO.format(host=host_id, detail=reason[:200])
        elif todo is NoticeKind.R2_PLACE_DOWN:
            text = R2_PLACE_DOWN_TODO_KO.format(host=host_id, reason=reason[:200])
        else:
            return
        store.set_notice(
            self.conn,
            store.notice_key(todo, host_id),
            kind=todo,
            text_ko=text,
            level="high",
            target_id=host_id,
        )

    def _r2_up(self, host_id: str, *, now: float) -> None:
        rec = store.get_r2_place(self.conn, host_id)
        if rec is None or not rec.down:
            return
        if store.set_r2_up(self.conn, host_id, now=now):
            self.emit(
                events.Kind.R2_PLACE,
                events.Level.INFO,
                subjects={"host": host_id},
                payload={"state": "up", "reason": ""},
            )
            self._log(f"R2 place {host_id} up again")
        store.clear_notice(self.conn, store.notice_key(NoticeKind.R2_PLACE_DOWN, host_id))
        store.clear_notice(self.conn, store.notice_key(NoticeKind.R2_EXE_MISSING, host_id))

    def _image_wide_missing(self, infra_error: str | None) -> bool:
        """The missing runner is one every check at the place needs: the JUnit reader, or
        the executable of some repository's full_test (a readiness check looks it up)."""
        text = infra_error or ""
        if dk.READER_MISSING_KO in text:
            return True
        missing, exe = missing_runner(text)
        if not missing or exe is None:
            return False
        for repo in store.list_repos(self.conn):
            ft = criterion_from_json(store.kv_get(self.conn, kv_full_test(repo.id)))
            if ft is not None and ft.argv and ft.argv[0] == exe:
                return True
        return False

    def card_runner_missing(self, infra_error: str | None) -> str | None:
        """DN-21: hold text when the image lacks what only this card's command needs (an
        executable no repository's full_test uses, or a module ``-m`` loads), else None.
        Such a card is held as a card problem (DN-02: unholding waits for a change of the
        card or the image); the place stays up, since a readiness check cannot see it
        and other cards' checks still run there."""
        missing, _exe = missing_runner(infra_error)
        if not missing or self._image_wide_missing(infra_error):
            return None
        return R2_CARD_RUNNER_KO.format(detail=(infra_error or "")[:200])

    def r2_job_failed(self, host_id: str | None, card_id: str, infra_error: str | None) -> bool:
        """A check job of ``card_id`` hit an R2 problem at ``host_id`` (main thread). True
        when the place is down now: the caller only waits (no infra streak, no hold).
        Callers send a card-only missing runner (``card_runner_missing``) to a hold first."""
        if not host_id:
            return False
        now = self.now()
        st = self._r2_states().get(host_id)
        missing, exe = missing_runner(infra_error)
        with self.conn:
            if missing and self._image_wide_missing(infra_error):
                # The image lacks what every check needs: a to-do, not retries.
                if exe is not None and st is not None:
                    st.heads.add(exe)
                self._r2_down(host_id, (infra_error or "")[:300], now=now, todo=NoticeKind.R2_EXE_MISSING)
                return True
            rec = store.get_r2_place(self.conn, host_id)
            if rec is not None and rec.down:
                self._r2_down(host_id, rec.down_reason or (infra_error or "")[:300], now=now)
                return True
            n = store.note_r2_failure(self.conn, host_id, card_id, window_s=R2_DOWN_WINDOW_S, now=now)
            if n >= R2_DOWN_CARDS:
                why = f"카드 {n}개의 검사가 R2 장소 문제로 실패: {infra_error or '시간 초과'}"[:300]
                self._r2_down(host_id, why, now=now, todo=NoticeKind.R2_PLACE_DOWN)
                return True
        if st is not None and st.ok:
            st.recheck = True  # a free readiness check right away
        return False

    def r2_job_ok(self, host_id: str | None) -> None:
        """A check job got a clean answer from the place: a half-open place is up again.
        A place with a readiness check is brought up only by that check (a job sent
        before the place went down says nothing about why it did): it runs at once."""
        if not host_id:
            return
        st = self._r2_states().get(host_id)
        if st is not None:
            rec = store.get_r2_place(self.conn, host_id)
            if rec is not None and rec.down:
                st.recheck = True
            return
        with self.conn:
            self._r2_up(host_id, now=self.now())

    # ------------------------------------------------------------------ image measurement (DN-32)

    def _spawn_shadow_probe(self, host: HostConfig, backend: Any, st: PlaceRun) -> None:
        image_id = st.image_id
        assert image_id is not None
        if not (st.tools.get("python3") and st.tools.get("pytest")):
            # No Python test runner in the image: nothing there imports a shadow module.
            # The built-in lists are stored so the place does not wait for a measurement.
            self._on_shadow_probe(host.id, st, image_id, (), None)
            return
        st.measuring = True
        tmp = self.tmp_dir
        image = host.r2_image or ""

        def job() -> None:
            names: tuple[str, ...] | None = None
            why: str | None = None
            out = f"{DEFAULT_JUNIT_DIR}/shadow-{secrets.token_hex(8)}.txt"
            tar = dk.empty_tar(tmp)
            try:
                res = backend.run(
                    R2Job(
                        job_id=f"shadow-{secrets.token_hex(6)}",
                        tree_tar=tar,
                        commands=(
                            CommandPlan(
                                argv=("sh", "-c", protected.SHADOW_PROBE_SCRIPT, "sh", out), junit_path=out
                            ),
                        ),
                        timeout_s=SHADOW_PROBE_TIMEOUT_S,
                        memory_mb=SHADOW_PROBE_MEMORY_MB,
                        cpus=SHADOW_PROBE_CPUS,
                        pids_limit=SHADOW_PROBE_PIDS,
                        image=image,
                    )
                )
                cr = res.results[0] if res.results else None
                if res.infra_error is not None:
                    why = res.infra_error
                elif cr is None or cr.junit is None:
                    why = "측정 결과 파일이 없습니다"
                else:
                    names = protected.parse_shadow_probe(cr.junit.decode("utf-8", errors="replace"))
            except ValueError as e:
                why = f"측정이 끝나지 않았습니다 ({e})"
            except Exception as e:
                why = f"측정 중 오류 ({type(e).__name__})"
            finally:
                tar.unlink(missing_ok=True)
            self.post(lambda: self._on_shadow_probe(host.id, st, image_id, names, why))

        try:
            self.spawn(f"r2-shadow-{host.id}", job)
        except BaseException:
            st.measuring = False
            raise

    def _on_shadow_probe(
        self, host_id: str, st: PlaceRun, image_id: str, names: Sequence[str] | None, why: str | None
    ) -> None:
        st.measuring = False
        now = self.now()
        key = store.notice_key(NoticeKind.R2_PLACE_DOWN, host_id)
        with self.conn:
            if names is None:
                # The place waits for a measurement anyway (r2_place_ready): the breaker is
                # left alone, so a passing readiness check cannot make the place flap, and
                # the next try backs off per image id.
                n = (st.shadow_fails.get(image_id, (0, 0.0, ""))[0]) + 1
                reason = (why or "?")[:200]
                st.shadow_fails[image_id] = (
                    n,
                    now + min(R2_PROBE_CAP_S, R2_PROBE_BASE_S * 2 ** (n - 1)),
                    reason,
                )
                more = (
                    R2_MEASURE_STOPPED_KO.format(tries=SHADOW_PROBE_TRIES)
                    if n >= SHADOW_PROBE_TRIES
                    else R2_MEASURE_RETRY_KO.format(n=n, tries=SHADOW_PROBE_TRIES)
                )
                text = R2_MEASURE_FAILED_KO.format(host=host_id, why=reason) + ". " + more
                self.emit(
                    events.Kind.R2_IMAGE_PROBE,
                    events.Level.HIGH if n == 1 or n >= SHADOW_PROBE_TRIES else events.Level.WARN,
                    subjects={"host": host_id},
                    payload={"image": image_id[:19], "ok": False, "tries": n, "reason": reason},
                )
                store.set_notice(
                    self.conn,
                    key,
                    kind=NoticeKind.R2_PLACE_DOWN,
                    text_ko=text,
                    level="high",
                    target_id=host_id,
                )
                return
            st.shadow_fails.pop(image_id, None)
            rec = store.get_r2_place(self.conn, host_id)
            if rec is None or not rec.down:
                store.clear_notice(self.conn, key)
            stored = store.merge_image_shadow_names(
                self.conn, image_id, {*protected.BUILTIN_SHADOW_NAMES, *names}, now=now
            )
            self.emit(
                events.Kind.R2_IMAGE_PROBE,
                events.Level.INFO,
                subjects={"host": host_id},
                payload={"image": image_id[:19], "names": len(stored)},
            )

    # ------------------------------------------------------------------ stored results (DN-13)

    def remember_check(
        self,
        card: Card,
        *,
        purpose: CheckPurpose,
        key: str | None,
        from_tree: str | None,
        tree: str | None,
        report: pipeline.CheckReport,
        attempt_id: str | None = None,
    ) -> None:
        """Store a clean result (never an R2 problem or a card problem). PASS only when no
        test flipped on a rerun (flaky tests make it FLAKY)."""
        if key is None or not from_tree or not tree or report.infra or report.card_problem:
            return
        if report.ok:
            outcome = CheckOutcome.FLAKY if report.flaky else CheckOutcome.PASS
        else:
            outcome = CheckOutcome.FAIL
        with self.conn:
            store.put_check_result(
                self.conn,
                repo_id=card.repo_id,
                purpose=purpose,
                tree=tree,
                config_key=key,
                outcome=outcome,
                report={
                    "stage": report.stage.value,
                    "failures": len(report.failures),
                    "flaky": len(report.flaky),
                },
                from_tree=from_tree,
                card_id=card.id,
                attempt_id=attempt_id,
                now=self.now(),
            )

    def reusable_check(self, card: Card, job: dict[str, Any], cand: Any) -> store.CheckResultRecord | None:
        """Main thread, before a merge recheck: an earlier PASS of exactly these inputs (the
        attempt's own checks when main has not moved, or an earlier recheck of this tree).
        The worker still compares the from tree it computes. Sets ``job["check_key"]``
        and loads main's stored baseline into the job's cache."""
        r2 = job.get("r2")
        if r2 is None:
            return None
        att = job["att"]
        try:
            base_tree = self.canonical(card.repo_id).tree_of(cand.main_old)
        except Exception as e:  # no reuse then: the recheck runs as before
            self._log(f"stored check of {card.id} not looked up: {e!r}")
            return None
        self.load_baseline(card.repo_id, job["baseline_cache"], base_tree, job["full_test"], r2)
        key = check_key(
            card,
            phase="merge",
            base_tree=base_tree,
            pin=job["pin"],
            full_test=job["full_test"],
            acc_paths=job["acc_paths"],
            goal_ids=job["goal_ids"],
            r2=r2,
        )
        job["check_key"] = key
        if card.spec.kind is CardKind.TEST:
            return None
        if cand.main_old == att.base_sha and cand.tree == att.result_tree:
            rec = store.get_check_result(
                self.conn,
                repo_id=card.repo_id,
                purpose=CheckPurpose.ATTEMPT,
                tree=att.result_tree,
                config_key=key,
                from_tree=att.start_tree,
            )
            if rec is not None and rec.outcome is CheckOutcome.PASS:
                return rec
        rec = store.latest_check_result(
            self.conn, card.repo_id, CheckPurpose.RECHECK, tree=cand.tree, config_key=key
        )
        if rec is not None and rec.outcome is CheckOutcome.PASS:
            return rec
        return None

    def _saved_baselines(self) -> set[tuple[str, str, str, int]]:
        return self.__dict__.setdefault("_saved_baseline_marks", set())

    def load_baseline(
        self,
        repo_id: str,
        cache: Any,
        tree: str,
        full_test: DoneCriterion | None,
        r2: pipeline.R2Plan | None,
    ) -> None:
        """Main thread: put the stored baseline of ``tree`` into the job's cache, so a
        restart does not run main's full tests again (DN-13)."""
        if full_test is None or r2 is None or (tree, full_test) in cache:
            return
        ck = _baseline_key(r2, full_test)
        rec = store.latest_check_result(self.conn, repo_id, CheckPurpose.BASELINE, tree=tree, config_key=ck)
        if rec is None or rec.outcome not in (CheckOutcome.PASS, CheckOutcome.FAIL):
            return
        report = junit_from_json(rec.report.get("report"))
        if report is None:
            return
        reruns = [junit_from_json(r) for r in rec.report.get("reruns") or ()]
        if any(r is None for r in reruns):
            reruns = []
        cache[(tree, full_test)] = pipeline.Baseline(
            report=report, reruns=tuple(r for r in reruns if r is not None) or None
        )
        self._saved_baselines().add((repo_id, tree, ck, len(reruns)))

    def save_baselines(self, repo_id: str, cache: Mapping[Any, Any], r2: pipeline.R2Plan | None) -> None:
        """Main thread, after a check job: store the baselines it measured (DN-13)."""
        if r2 is None:
            return
        saved = self._saved_baselines()
        for key, b in list(cache.items()):
            if not (isinstance(key, tuple) and len(key) == 2 and isinstance(key[1], DoneCriterion)):
                continue
            tree, ft = key
            ck = _baseline_key(r2, ft)
            mark = (repo_id, tree, ck, len(b.reruns or ()))
            if mark in saved:
                continue
            saved.add(mark)
            report = {"report": junit_to_json(b.report), "reruns": [junit_to_json(r) for r in b.reruns or ()]}
            with self.conn:
                store.put_check_result(
                    self.conn,
                    repo_id=repo_id,
                    purpose=CheckPurpose.BASELINE,
                    tree=tree,
                    config_key=ck,
                    outcome=_baseline_outcome(b.report),
                    report=report,
                    now=self.now(),
                )

    def _baseline_tick(self, now: float) -> None:
        """Main's full-test baseline before a paid attempt needs it (DN-13). Only places
        with a readiness check (real docker) run it: a test fake's jobs stay its own."""
        due: dict[str, float] = self.__dict__.setdefault("_baseline_due", {})
        running: set[str] = self.__dict__.setdefault("_baseline_running", set())
        r2: pipeline.R2Plan | None = None
        for repo in store.list_repos(self.conn):
            if repo.id in running or now < due.get(repo.id, 0.0):
                continue
            if r2 is None:
                r2 = self.r2_plan()
                if r2 is None or not _has_preflight(r2.backend):
                    return
            due[repo.id] = now + BASELINE_LOOK_S
            ft = criterion_from_json(store.kv_get(self.conn, kv_full_test(repo.id)))
            if ft is None:
                self._set_baseline_block(repo.id, None)
                continue
            try:
                canonical = self.canonical(repo.id)
                head = canonical.ref_value(MAIN_REF)
                tree = canonical.tree_of(head) if head is not None else None
            except Exception as e:  # a busy lock or a missing clone: looked at again later
                self._log(f"baseline of {repo.id} not looked at: {e!r}")
                continue
            if tree is None:
                continue
            cache = self.baselines.setdefault(repo.id, {})
            self.load_baseline(repo.id, cache, tree, ft, r2)
            if (tree, ft) in cache:
                self._set_baseline_block(repo.id, None)
                continue
            key = _baseline_key(r2, ft)
            rec = store.latest_check_result(
                self.conn, repo.id, CheckPurpose.BASELINE, tree=tree, config_key=key
            )
            if rec is not None and rec.outcome in (CheckOutcome.COLLECT_ERROR, CheckOutcome.NO_RUNNER):
                why = str(rec.report.get("why") or rec.outcome.value)
                self._set_baseline_block(repo.id, why, ft=ft, outcome=rec.outcome)
                continue
            retry: dict[str, tuple[int, float, str, str]] = self.__dict__.setdefault("_baseline_retry", {})
            back = retry.get(repo.id)
            if back is not None and (back[2], back[3]) == (tree, key) and now < back[1]:
                continue  # robustness: the last run for this tree and place failed; backing off
            self._spawn_baseline(repo.id, canonical, tree, ft, r2)

    def _baseline_failed(self, repo_id: str, tree: str, r2: Any, ft: DoneCriterion) -> None:
        """A baseline run that says nothing about main (an R2 problem, a kill, an error):
        run again for the same tree and place only after a growing wait."""
        retry: dict[str, tuple[int, float, str, str]] = self.__dict__.setdefault("_baseline_retry", {})
        key = _baseline_key(r2, ft)
        back = retry.get(repo_id)
        n = back[0] + 1 if back is not None and (back[2], back[3]) == (tree, key) else 1
        wait = min(BASELINE_RETRY_CAP_S, BASELINE_RETRY_BASE_S * 2 ** (n - 1))
        retry[repo_id] = (n, self.now() + wait, tree, key)

    def _spawn_baseline(self, repo_id: str, canonical: Any, tree: str, ft: DoneCriterion, r2: Any) -> None:
        running: set[str] = self.__dict__["_baseline_running"]
        running.add(repo_id)
        tmp = self.tmp_dir
        # The cache of the place this job runs on: r2_plan() drops it when the place
        # changes meanwhile, so a late result never lands in another place's cache.
        cache = self.baselines.setdefault(repo_id, {})

        def job() -> None:
            runs: Any = None
            err: BaseException | None = None
            try:
                runs = pipeline.run_job(
                    r2,
                    canonical,
                    tree=tree,
                    criteria=(ft,),
                    job_id=f"base-{secrets.token_hex(5)}",
                    tmp_dir=tmp,
                    check_output=False,  # main's merged code, as the checks' own base runs
                )
            except Exception as e:
                err = e
            self.post(lambda: self._on_baseline(repo_id, tree, ft, r2, runs, err, cache=cache))

        try:
            self.spawn(f"baseline-{repo_id}", job)
        except BaseException:
            running.discard(repo_id)
            raise

    def _on_baseline(
        self,
        repo_id: str,
        tree: str,
        ft: DoneCriterion,
        r2: Any,
        runs: Any,
        err: BaseException | None,
        *,
        cache: dict[Any, Any] | None = None,
    ) -> None:
        self.__dict__["_baseline_running"].discard(repo_id)
        self.__dict__.setdefault("_baseline_due", {})[repo_id] = self.now() + BASELINE_LOOK_S
        if err is not None or runs is None:
            self._log(f"baseline of {repo_id} not measured: {err!r}")
            self._baseline_failed(repo_id, tree, r2, ft)
            return
        if runs.cleanup_error:
            self.report_r2_cleanup([runs.cleanup_error], repo=repo_id)
        why: str | None = None
        measured: pipeline.Baseline | None = None
        if runs.infra:
            missing, _exe = missing_runner(runs.infra_error)
            if not missing:
                self._log(f"baseline of {repo_id}: R2 problem: {runs.infra_error or 'timeout'}")
                self._baseline_failed(repo_id, tree, r2, ft)
                return  # an R2 problem says nothing about main; looked at again later
            outcome, why = CheckOutcome.NO_RUNNER, runs.infra_error or ""
        else:
            run = runs.runs[0]
            if run.exit_code in (126, 127):
                outcome, why = CheckOutcome.NO_RUNNER, f"러너를 실행하지 못했습니다 (exit {run.exit_code})"
            elif run.report is None and (run.exit_code is None or run.exit_code >= 128):
                # Killed (the memory cap's 137, a signal) before its JUnit file: says
                # nothing about main's collection; run again later, nothing stored.
                self._log(f"baseline of {repo_id} killed (exit {run.exit_code}): {run.junit_problem_ko}")
                self._baseline_failed(repo_id, tree, r2, ft)
                return
            elif run.report is None:
                outcome, why = CheckOutcome.COLLECT_ERROR, run.junit_problem_ko or "JUnit 결과가 없습니다"
            elif run.report.collection_errors:
                outcome = CheckOutcome.COLLECT_ERROR
                why = "모으지 못한 파일: " + ", ".join(run.report.collection_errors[:3])
            else:
                outcome = _baseline_outcome(run.report)
                measured = pipeline.Baseline(report=run.report)
                target = cache if cache is not None else self.baselines.setdefault(repo_id, {})
                target.setdefault((tree, ft), measured)
        self.__dict__.setdefault("_baseline_retry", {}).pop(repo_id, None)
        blocks = outcome in (CheckOutcome.COLLECT_ERROR, CheckOutcome.NO_RUNNER)
        with self.conn:
            if blocks:
                store.put_check_result(
                    self.conn,
                    repo_id=repo_id,
                    purpose=CheckPurpose.BASELINE,
                    tree=tree,
                    config_key=_baseline_key(r2, ft),
                    outcome=outcome,
                    report={"why": (why or "")[:300]},
                    now=self.now(),
                )
            self.emit(
                events.Kind.BASELINE,
                events.Level.WARN if blocks else events.Level.INFO,
                subjects={"repo": repo_id},
                payload={"outcome": outcome.value, "tree": tree[:12]},
            )
        if measured is not None:
            # Only this job's measurement, under the place it ran on.
            self.save_baselines(repo_id, {(tree, ft): measured}, r2)
        self._set_baseline_block(repo_id, why if blocks else None, ft=ft, outcome=outcome)

    def _set_baseline_block(
        self,
        repo_id: str,
        why: str | None,
        *,
        ft: DoneCriterion | None = None,
        outcome: CheckOutcome = CheckOutcome.COLLECT_ERROR,
    ) -> None:
        blocks = self._baseline_blocks()
        key = store.notice_key(NoticeKind.BASELINE_BLOCKED, repo_id)
        if why is None:
            # The notice outlives the in-memory block across a restart: look at the row.
            if blocks.pop(repo_id, None) is not None or store.get_notice(self.conn, key) is not None:
                with self.conn:
                    store.clear_notice(self.conn, key)
            return
        what = "실행하지 못했습니다" if outcome is CheckOutcome.NO_RUNNER else "모으지 못했습니다"
        argv = " ".join(ft.argv) if ft is not None else "?"
        text = BASELINE_BLOCKED_KO.format(repo=repo_id, argv=argv[:80], what=what, why=why[:200])
        blocks[repo_id] = text[:300]
        with self.conn:
            store.set_notice(
                self.conn,
                key,
                kind=NoticeKind.BASELINE_BLOCKED,
                text_ko=text,
                level="high",
                target_id=repo_id,
                now=self.now(),
            )

    # ------------------------------------------------------------------ what the person sees (DN-19)

    def r2_preflight_lines(self) -> list[str]:
        """The last readiness check of each docker host, for ``orch policy diff``."""
        out: list[str] = []
        for hid, st in sorted(self._r2_states().items()):
            if st.ok is None:
                out.append(f"R2 장소({hid}): {R2_CHECKING_KO}")
            elif st.ok:
                root = " (rootful docker: ssh 계정이 VM의 root와 같습니다)" if st.warned_root else ""
                out.append(f"R2 장소({hid}): 준비됨{root}")
            else:
                out.append(R2_PREFLIGHT_FAILED_KO.format(host=hid, stage=st.stage, detail=st.detail)[:300])
        return out

    def r2_runner_notes(self, cards: Sequence[Card]) -> list[str]:
        """Intake: a card command whose executable the ready image is not known to have.
        A warning only; an unknown one is looked up at the next readiness check."""
        tools: dict[str, bool] = {}
        ready = [st for st in self._r2_states().values() if st.ok and st.image_id]
        for st in ready:
            img = store.get_r2_image(self.conn, st.image_id or "")
            for name, found in ((img.tools if img is not None else None) or st.tools).items():
                tools[name] = tools.get(name, False) or bool(found)
        if not ready:
            return []
        lookups: set[str] = self.__dict__.setdefault("_r2_lookups", set())
        notes: list[str] = []
        for card in cards:
            for c in card.spec.done_criteria:
                head = c.argv[0] if c.argv else ""
                if not dk.TOOL_NAME.match(head) or tools.get(head):
                    continue
                if head in tools:
                    notes.append(
                        f"{card.id}: 검사 명령 {head}이(가) R2 이미지에 없습니다 (r2_image 확인 필요)"
                    )
                else:
                    notes.append(
                        f"{card.id}: 검사 명령 {head}이(가) R2 이미지에 있는지 아직 모릅니다 (곧 확인)"
                    )
                    lookups.add(head)
                    for st in ready:
                        st.recheck = True
        return notes
