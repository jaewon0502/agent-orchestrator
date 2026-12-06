"""What the manager watches in the person's setup (lane "human setup" of the enforce round).

- DN-37: private directories open to group or others go back to 0700 at start, with a
  ``permissions`` event naming the directory relative to its root (never its full path).
- DN-06 (c): instruction files (``CLAUDE.md``, ``AGENTS.md``, ``GEMINI.md``, ``.agents``)
  in the state root or above it: a '지금 할 일' warning to move the state root. Workers
  and judges run below it and an agent CLI may read such files from a parent directory.
  Launches are not blocked (DESIGN §16.8: warn only in P1a).
- DN-10 (b): with a ``claude_plan`` offering, whether the setup-token keychain item is
  there (``security find-generic-password`` without ``-w``: attributes only, no secret),
  at start, after policy apply and after ``cred_add`` (then the value's shape is read
  once, as a launch would). Missing: a to-do that opens the token step; a keychain error:
  ``keychain_pause``. Runs on a worker thread; the result is posted.
- DN-11: the setup-token's age from ``cred_meta`` (``cred_add``, or the setup guide's
  setup.json when the manager was down). From day 330 a to-do (the token step); 7 days
  before the one-year end a HIGH ``cred_expiring`` event. Unknown age: a to-do that asks
  the issue date once. The secret is never read for this.
- DN-09: the person's repository main against the canonical main, read-only (rev-parse,
  merge-base --is-ancestor, with a time limit, on a worker thread), when a goal is added
  to a registered repo and when a goal is done, and again hourly while a notice is shown.
  The source ahead: a warning with both SHAs and the commands. The canonical ahead: a
  to-do with the ``git remote add orch`` / ``git fetch orch main`` commands, gone once
  the source holds the canonical main. Nothing is pulled or pushed automatically.

Every DB write here runs on the main thread.
"""

from __future__ import annotations

import math
import os
import shlex
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from orch import creds, events, owner_names
from orch.gitops import Git, GitError
from orch.human.protocol import Op
from orch.human.render import TOKEN_REINSERT_KO
from orch.manager.repos import MAIN_REF
from orch.model import NoticeKind, Offering
from orch.router import disable_reason_ko
from orch.store import repo as store
from orch.types import Outcome

TOKEN_KIND = creds.CLAUDE_TOKEN_ACCOUNT
CLAUDE_PLAN_ROUTE = "claude_plan"
#: P1a-DEFAULT: the setup checks (instruction files, token age, keychain item, DN-09
#: notices) run again this often.
SETUP_CHECK_EVERY_S = 3600.0
#: P1a-DEFAULT: the keychain item check again after the keychain did not answer.
TOKEN_RECHECK_S = 600.0
DAY_S = 86400.0
#: DN-11: a setup-token lasts one year; a to-do from day 330, HIGH 7 days before the end.
TOKEN_LIFE_DAYS = 365
TOKEN_WARN_DAYS = 330
TOKEN_HIGH_DAYS_LEFT = 7
#: DN-06 (c): names that steer an agent CLI from its work directory or a parent of it.
INSTRUCTION_NAMES = ("CLAUDE.md", "AGENTS.md", "GEMINI.md", ".agents")
#: P1a-DEFAULT: the time limit of each git call of the DN-09 compare.
SOURCE_COMPARE_TIMEOUT_S = 20.0

TOKEN_MISSING_KO = (
    "Claude 토큰(setup-token)이 키체인에 없습니다. claude_plan offering은 토큰 없이 돌지 못합니다. "
    "이 항목을 골라 토큰을 넣으세요"
)
TOKEN_API_KEY_KO = (
    "키체인의 Claude 토큰 자리에 API 키(sk-ant-api·sk-ant-admin)가 들어 있습니다. claude_plan은 "
    "`claude setup-token`이 만든 토큰만 씁니다. 이 항목을 골라 다시 넣으세요"
)
TOKEN_UNKNOWN_SHAPE_KO = (
    "키체인의 Claude 토큰이 setup-token 모양(sk-ant-oat…)이 아닙니다. `claude setup-token`이 만든 "
    "값인지 확인하세요. 맞으면 그대로 둬도 됩니다"
)
TOKEN_AGE_UNKNOWN_KO = (
    "Claude 토큰의 발급일을 모릅니다. setup-token은 1년 동안 쓸 수 있어, 발급일을 알면 만료 전에 "
    "알려 드립니다. 이 항목을 골라 발급일을 적거나 토큰을 다시 넣으세요"
)
TOKEN_REFUSED_KO = "Claude 토큰이 키체인에 없거나 쓸 수 없어 켜지 않았습니다. 먼저 토큰을 넣으세요"
TOKEN_STEP_HINT_KO = "(홈 화면 '지금 할 일'의 토큰 항목, 또는 o 설정 → 2 Claude 토큰 넣기·바꾸기)"


def _date(t: float) -> str:
    return time.strftime("%Y-%m-%d", time.localtime(t))


def instruction_files(dirs: list[Path]) -> list[Path]:
    """Instruction files in ``dirs`` and every parent of them, nearest first, each once."""
    seen: set[Path] = set()
    found: list[Path] = []
    for start in dirs:
        for d in (start, *start.parents):
            if d in seen:
                continue
            seen.add(d)
            for name in INSTRUCTION_NAMES:
                p = d / name
                if os.path.lexists(p):
                    found.append(p)
    return found


@dataclass(frozen=True, slots=True)
class TokenCheck:
    """``state``: "present", "missing" or "error" (the keychain did not answer).
    ``shape``: ``creds.token_shape`` of the value when it was read, else None."""

    state: str
    shape: str | None = None
    reason_ko: str = ""


@dataclass(frozen=True, slots=True)
class SourceCompare:
    """DN-09: one compare of the person's main and the canonical main.
    ``ok`` False: it could not be read (``reason``); nothing is concluded."""

    repo_id: str
    ok: bool
    source_main: str | None = None
    canonical_main: str | None = None
    source_has_canonical: bool = True  # the canonical main is in the source main's history
    canonical_has_source: bool = True  # the source main is in the canonical main's history
    reason: str = ""


def compare_source(
    git: Git, repo_id: str, source: Path, canonical: Path, *, timeout: float = SOURCE_COMPARE_TIMEOUT_S
) -> SourceCompare:
    """Read-only: rev-parse both mains, then ``merge-base --is-ancestor`` where both
    commits are known. Writes nothing in either repository."""

    def run(where: list[str], args: list[str], ok: tuple[int, ...] = (0, 1, 128)) -> Any:
        return git.run([*where, *args], ok=ok, timeout=timeout)

    src = ["-C", str(source)]
    can = [f"--git-dir={canonical}"]
    try:
        r = run(src, ["rev-parse", "--verify", "--quiet", f"{MAIN_REF}^{{commit}}"])
        if r.returncode != 0:
            return SourceCompare(repo_id, False, reason="원래 저장소에 main이 없습니다")
        s_main = r.stdout.strip().decode("ascii")
        r = run(can, ["rev-parse", "--verify", "--quiet", f"{MAIN_REF}^{{commit}}"])
        if r.returncode != 0:
            return SourceCompare(repo_id, False, reason="정본에 main이 없습니다")
        c_main = r.stdout.strip().decode("ascii")
        if s_main == c_main:
            return SourceCompare(repo_id, True, s_main, c_main)

        def contains(where: list[str], old: str, new: str) -> bool:
            if run(where, ["cat-file", "-e", f"{old}^{{commit}}"]).returncode != 0:
                return False
            return run(where, ["merge-base", "--is-ancestor", old, new], ok=(0, 1)).returncode == 0

        return SourceCompare(
            repo_id,
            True,
            s_main,
            c_main,
            source_has_canonical=contains(src, c_main, s_main),
            canonical_has_source=contains(can, s_main, c_main),
        )
    except (GitError, OSError, UnicodeDecodeError) as e:
        return SourceCompare(repo_id, False, reason=f"git 비교 실패({type(e).__name__})")


@dataclass
class _SetupState:
    next_at: float | None = None
    token_at: float | None = None
    token_read: bool = False
    token_running: bool = False
    source_due: set[str] = field(default_factory=set)
    source_running: set[str] = field(default_factory=set)


class SetupChecksMixin:
    """Mixed into ``Manager``; uses its conn, clock, paths, spawn/post and emit."""

    conn: Any
    paths: Any
    credential_source: Any

    def _setup(self) -> _SetupState:
        s = self.__dict__.get("_setup_state")
        if s is None:
            s = self.__dict__["_setup_state"] = _SetupState()
        return s

    # ------------------------------------------------------------------ start and tick

    def setup_checks_start(self) -> None:
        """At start, after recovery (main thread)."""
        tightened, refused = self.paths.tighten_private_dirs()
        with self.conn:
            for d, mode in tightened:
                self.emit(
                    events.Kind.PERMISSIONS,
                    events.Level.WARN,
                    payload={
                        "about": "tightened",
                        "path_kind": self.paths.private_dir_kind(d),
                        "mode": f"{mode:o}",
                    },
                )
            for d in refused:
                self.emit(
                    events.Kind.PERMISSIONS,
                    events.Level.HIGH,
                    payload={"about": "not_private", "path_kind": self.paths.private_dir_kind(d)},
                )
        self._hourly_setup_checks()

    def _hourly_setup_checks(self) -> None:
        s = self._setup()
        s.next_at = self.now() + SETUP_CHECK_EVERY_S
        self._check_instruction_files()
        self._token_age_check()
        self.request_token_check()
        for n in store.list_notices(self.conn):
            if n.kind in (NoticeKind.SOURCE_AHEAD, NoticeKind.RESULT_FETCH) and n.target_id:
                s.source_due.add(n.target_id)

    def _setup_tick(self, now: float) -> None:
        s = self._setup()
        if s.next_at is not None and now >= s.next_at:
            self._hourly_setup_checks()
        self._token_tick(now)
        self._source_tick()

    def setup_after_policy_apply(self) -> None:
        """claude_plan offerings may be new or gone: check the token again."""
        self._token_age_check()
        self.request_token_check()

    # ------------------------------------------------------------------ DN-06 (c)

    def _check_instruction_files(self) -> None:
        root = self.paths.state_root
        found = instruction_files([root / "worktrees", root / "attempts", root / "tmp"])
        key = store.notice_key(NoticeKind.STATE_ROOT_INSTRUCTIONS)
        if not found:
            store.clear_notice(self.conn, key)
            return
        shown = ", ".join(str(p) for p in found[:4]) + (f" 외 {len(found) - 4}개" if len(found) > 4 else "")
        text = (
            f"상태 폴더 위에 에이전트 지시 파일이 있습니다: {shown}. 작업자와 판정자는 그 아래에서 돌아 "
            "agy 같은 CLI가 이 파일을 읽을 수 있습니다(Claude는 끔). 이런 파일이 없는 곳으로 상태 폴더를 "
            "옮기세요(ORCH_STATE_HOME). 작업은 막지 않습니다"
        )
        store.set_notice(
            self.conn,
            key,
            kind=NoticeKind.STATE_ROOT_INSTRUCTIONS,
            text_ko=text,
            level="warn",
            now=self.now(),
        )

    # ------------------------------------------------------------------ DN-10 (b)

    def _claude_plan_offerings(self) -> list[Any]:
        return [st for st in store.list_offerings(self.conn) if st.offering.route == CLAUDE_PLAN_ROUTE]

    def request_token_check(self, *, read_value: bool = False) -> None:
        """Check the setup-token keychain item on the next tick (main thread).
        ``read_value``: read the value once to check its shape (after ``cred_add``)."""
        s = self._setup()
        now = self.now()
        s.token_at = now if s.token_at is None else min(s.token_at, now)
        s.token_read = s.token_read or read_value

    def _token_tick(self, now: float) -> None:
        s = self._setup()
        if s.token_running or s.token_at is None or now < s.token_at:
            return
        s.token_at = None
        if not self._claude_plan_offerings():
            store.clear_notice(self.conn, store.notice_key(NoticeKind.TOKEN_MISSING, TOKEN_KIND))
            s.token_read = False
            return
        read, s.token_read = s.token_read, False
        if not read and not callable(getattr(self.credential_source, "exists", None)):
            return  # a source that cannot tell without the secret: checked at launch
        s.token_running = True
        self.spawn("token-check", self._token_job, read)

    def _token_job(self, read: bool) -> None:
        """Worker thread; never touches the DB. The value, when read, is dropped here."""
        src = self.credential_source
        try:
            if read:
                value = src.read(TOKEN_KIND)
                res = TokenCheck("present", creds.token_shape(value)) if value else TokenCheck("missing")
            else:
                res = TokenCheck("present" if src.exists(TOKEN_KIND) else "missing")
        except creds.CredentialReadError as e:
            res = TokenCheck("error", reason_ko=str(e)[:200])
        except Exception as e:
            res = TokenCheck("error", reason_ko=f"확인 중 오류({type(e).__name__})")
        self.post(lambda: self._on_token_check(res))

    def _on_token_check(self, res: TokenCheck) -> None:
        s = self._setup()
        s.token_running = False
        key = store.notice_key(NoticeKind.TOKEN_MISSING, TOKEN_KIND)
        offerings = self._claude_plan_offerings()
        if res.state == "error":
            if offerings:
                self.keychain_pause(offerings[0].offering, res.reason_ko)
            s.token_at = self.now() + TOKEN_RECHECK_S
            return
        if not offerings:
            store.clear_notice(self.conn, key)
            return
        if res.state == "missing":
            text, level = TOKEN_MISSING_KO, "high"
        elif res.shape == "api_key":
            text, level = TOKEN_API_KEY_KO, "high"
        elif res.shape == "unknown":
            text, level = TOKEN_UNKNOWN_SHAPE_KO, "warn"
        else:
            store.clear_notice(self.conn, key)
            self._token_age_check()
            return
        store.set_notice(
            self.conn,
            key,
            kind=NoticeKind.TOKEN_MISSING,
            text_ko=text,
            level=level,
            target_id=TOKEN_KIND,
            op=Op.CRED_ADD.value,
            now=self.now(),
        )
        self._token_age_check()

    def token_enable_refusal_ko(self, offering: Offering) -> str | None:
        """DN-10 (c): why a claude_plan offering may not be turned on now, else None."""
        if offering.route != CLAUDE_PLAN_ROUTE:
            return None
        n = store.get_notice(self.conn, store.notice_key(NoticeKind.TOKEN_MISSING, TOKEN_KIND))
        if n is None or n.level != "high":
            return None
        return f"{TOKEN_REFUSED_KO} {TOKEN_STEP_HINT_KO}"

    def claude_auth_invalid_relabel(self, offering: Offering, classification: Any) -> None:
        """DN-11: a claude_plan offering an auth_invalid run turned off carries the token
        reason, so the token step's ``cred_add`` turns it back on. Inside ``with conn``."""
        if (
            offering.route != CLAUDE_PLAN_ROUTE
            or getattr(classification, "outcome", None) is not Outcome.AUTH_INVALID
        ):
            return
        st = store.get_offering(self.conn, offering.id)
        auth_ko = disable_reason_ko(Outcome.AUTH_INVALID)
        if st is not None and st.disabled and auth_ko is not None and st.disabled_reason == auth_ko:
            store.disable_offering(
                self.conn, offering.id, f"{TOKEN_REINSERT_KO}: {auth_ko}"[:300], now=self.now()
            )

    # ------------------------------------------------------------------ DN-11

    def _token_meta(self) -> Any:
        """``cred_meta`` of the setup-token; a newer value the setup guide wrote to
        setup.json while the manager was down is taken first."""
        meta = store.get_cred_meta(self.conn, TOKEN_KIND)
        saved = owner_names.read_setup_file(self.paths).get("claude_token")
        if isinstance(saved, dict):
            added, issued = saved.get("added_at"), saved.get("issued_at")
            num = (int, float)
            if (
                isinstance(added, num)
                and not isinstance(added, bool)
                and (meta is None or meta.added_at is None or meta.added_at < added)
            ):
                issued_at = (
                    float(issued) if isinstance(issued, num) and not isinstance(issued, bool) else None
                )
                meta = store.record_cred_added(
                    self.conn, TOKEN_KIND, added_at=float(added), issued_at=issued_at, now=self.now()
                )
        return meta

    def _token_age_check(self) -> None:
        key = store.notice_key(NoticeKind.TOKEN_AGE, TOKEN_KIND)
        missing = store.get_notice(self.conn, store.notice_key(NoticeKind.TOKEN_MISSING, TOKEN_KIND))
        if not self._claude_plan_offerings() or (missing is not None and missing.level == "high"):
            store.clear_notice(self.conn, key)
            return
        meta = self._token_meta()
        now = self.now()
        common = {"kind": NoticeKind.TOKEN_AGE, "target_id": TOKEN_KIND, "op": Op.CRED_ADD.value, "now": now}
        if meta is None or meta.issued_at is None:
            store.set_notice(self.conn, key, text_ko=TOKEN_AGE_UNKNOWN_KO, level="info", **common)
            return
        end = meta.issued_at + TOKEN_LIFE_DAYS * DAY_S
        if now - meta.issued_at < TOKEN_WARN_DAYS * DAY_S:
            store.clear_notice(self.conn, key)
            return
        days_left = math.ceil((end - now) / DAY_S)
        level = "high" if days_left <= TOKEN_HIGH_DAYS_LEFT else "warn"
        issued, ends = _date(meta.issued_at), _date(end)
        if days_left <= 0:
            text = f"Claude 토큰이 {ends}에 만료되었을 수 있습니다(발급 {issued})"
        else:
            text = f"Claude 토큰이 {ends}쯤 만료됩니다(발급 {issued}, 1년)"
        text += ". `claude setup-token`으로 새 토큰을 받아 이 항목에서 넣으세요"
        with self.conn:
            changed = store.set_notice(self.conn, key, text_ko=text, level=level, **common)
            if changed and level == "high":
                self.emit(
                    events.Kind.CRED_EXPIRING,
                    events.Level.HIGH,
                    payload={"kind": TOKEN_KIND, "days_left": max(days_left, 0)},
                )

    # ------------------------------------------------------------------ DN-09

    def request_source_compare(self, repo_id: str) -> None:
        """Compare the repo's source main and canonical main on the next tick (main thread)."""
        self._setup().source_due.add(repo_id)

    def _source_tick(self) -> None:
        s = self._setup()
        for rid in sorted(s.source_due - s.source_running):
            s.source_due.discard(rid)
            repo = store.get_repo(self.conn, rid)
            if repo is None:
                continue
            s.source_running.add(rid)
            git = self.canonicals.git
            source, canonical = Path(repo.source_path), Path(repo.canonical_path)
            self.spawn("source-compare", self._source_job, git, rid, source, canonical)

    def _source_job(self, git: Git, rid: str, source: Path, canonical: Path) -> None:
        """Worker thread; never touches the DB."""
        res = compare_source(git, rid, source, canonical)
        self.post(lambda: self._on_source_compare(res, source, canonical))

    def _on_source_compare(self, res: SourceCompare, source: Path, canonical: Path) -> None:
        s = self._setup()
        s.source_running.discard(res.repo_id)
        if not res.ok:
            self._log(f"source compare {res.repo_id}: {res.reason}")
            return
        rid = res.repo_id
        s_main, c_main = (res.source_main or "")[:12], (res.canonical_main or "")[:12]
        q_src, q_can = _sh(source), _sh(canonical)
        rows = (
            (
                NoticeKind.SOURCE_AHEAD,
                not res.canonical_has_source,
                "warn",
                f"{rid}: 원래 저장소 main {s_main}에 orch 정본 main {c_main}에 없는 커밋이 있습니다. orch는 "
                "정본 main에서 일하므로 이 커밋은 작업에 들어가지 않습니다(자동으로 당기지 않음). 차이 보기: "
                f"git -C {q_src} fetch {q_can} main, 그 뒤 git -C {q_src} log --oneline FETCH_HEAD..main. "
                f"정본 결과를 합치려면 그 뒤 git -C {q_src} merge FETCH_HEAD",
            ),
            (
                NoticeKind.RESULT_FETCH,
                not res.source_has_canonical,
                "info",
                f"{rid}: orch 정본 main {c_main}에 원래 저장소 main {s_main}에 없는 결과가 있습니다. "
                f"받으려면: git -C {q_src} remote add orch {q_can} (처음 한 번), "
                f"git -C {q_src} fetch orch main, 그 뒤 git -C {q_src} merge orch/main. "
                "원래 저장소에 들어오면 이 항목은 사라집니다",
            ),
        )
        with self.conn:
            for kind, shown, level, text in rows:
                key = store.notice_key(kind, rid)
                if not shown:
                    store.clear_notice(self.conn, key)
                    continue
                if store.set_notice(
                    self.conn, key, kind=kind, text_ko=text, level=level, target_id=rid, now=self.now()
                ):
                    self.emit(
                        events.Kind.SOURCE_REPO,
                        events.Level.WARN if level == "warn" else events.Level.INFO,
                        subjects={"repo": rid},
                        payload={"about": kind.value},
                    )


def _sh(p: Path) -> str:
    """A path as the person would type it in a shell (quoted when it needs to be)."""
    return shlex.quote(str(p))
