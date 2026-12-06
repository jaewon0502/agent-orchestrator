"""orch.mergeq: serial merge queue with the two-phase record (DESIGN §2.1, §3.1, §8.5, §9.1).

Real git in temp dirs and a real DB (store.db.open_db/migrate); data goes in
through the store.repo DAO functions. A crash is simulated with an exception
that is not an ``Exception``, so nothing in the code under test handles it.
"""

from __future__ import annotations

import hashlib
import os
import subprocess
from dataclasses import replace
from pathlib import Path

import pytest

from orch import events, ids, mergeq
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import FILE_MODE, Canonical, Git, TreeEntry
from orch.model import (
    Acceptance,
    AttemptRecord,
    Card,
    CardKind,
    CardSpec,
    CardState,
    Diversity,
    DoneCriterion,
    Goal,
    GoalState,
    MergeStatus,
    Repo,
    RoleName,
    Size,
    Verdict,
    VerdictValue,
)
from orch.store import repo as store
from orch.store.db import migrate, open_db

T0 = 1_000_000.0
ACC = ("tests/acceptance/search/**",)
ACC_FILE = "tests/acceptance/search/test_rank.py"
BUILD_FILE = "src/search.py"
E2E = ("tests/e2e/**",)
E2E_FILE = "tests/e2e/test_flow.py"
MAIN = "refs/heads/main"
APP_LINES = [f"line {i}\n" for i in range(1, 31)]


class Crash(BaseException):
    """Stands in for the process dying: no ``except Exception`` catches it."""


# ---------------------------------------------------------------------------
# helpers


def _env() -> dict[str, str]:
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.invalid",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.invalid",
    }


def sh_git(cwd: Path, *args: str) -> str:
    res = subprocess.run(["git", *args], cwd=cwd, env=_env(), capture_output=True, check=True)
    return res.stdout.decode().strip()


def tree_digest(root: Path) -> dict[str, str]:
    """Every file under ``root`` (``.git`` included): content hash, or link target."""
    out: dict[str, str] = {}
    for dirpath, dirnames, filenames in os.walk(root):
        for name in [*dirnames, *filenames]:
            p = Path(dirpath) / name
            rel = str(p.relative_to(root))
            if p.is_symlink():
                out[rel] = "link:" + os.readlink(p)
            elif p.is_file():
                out[rel] = hashlib.sha256(p.read_bytes()).hexdigest()
    return out


def source_state(src: Path) -> dict[str, object]:
    return {
        "head": (src / ".git" / "HEAD").read_bytes(),
        "refs": sh_git(src, "--no-optional-locks", "for-each-ref", "--format=%(objectname) %(refname)"),
        "files": tree_digest(src),
    }


class World:
    """A source repo, its canonical bare repo, and a migrated DB with R1 and G1."""

    def __init__(self, tmp_path: Path, git: Git):
        src = tmp_path / "source"
        (src / "src" / "auth").mkdir(parents=True)
        (src / "docs").mkdir()
        sh_git(src, "init", "-q", "-b", "main")
        (src / "README.md").write_text("hello\n")
        (src / "src" / "app.py").write_text("".join(APP_LINES))
        (src / "src" / "auth" / "login.py").write_text("def login():\n    return True\n")
        (src / "docs" / "contract.json").write_text('{"v": 1}\n')
        sh_git(src, "add", "-A")
        sh_git(src, "commit", "-qm", "init")
        self.source = src
        self.source_before = source_state(src)
        (tmp_path / "state" / "repos").mkdir(parents=True)
        self.canonical = git.ensure_canonical(src, tmp_path / "state" / "repos" / "R1.git", "main")
        self.conn = open_db(tmp_path / "orch.db")
        migrate(self.conn)
        store.insert_repo(
            self.conn,
            Repo(id="R1", source_path=str(src), canonical_path=str(self.canonical.path)),
            now=T0,
        )
        store.insert_goal(
            self.conn, Goal(id="G1", repo_id="R1", prompt="검색 기능", state=GoalState.ACTIVE), now=T0
        )

    # -- git

    def main(self) -> str:
        return self.canonical.rev_parse(MAIN)

    def tree(self, rev: str) -> str:
        return self.canonical.tree_of(rev)

    def blob(self, data: bytes) -> str:
        return self.canonical.run(["hash-object", "-w", "--stdin"], input=data).stdout.decode().strip()

    def with_files(self, tree: str, files: dict[str, bytes | None]) -> str:
        entries = dict(self.canonical.ls_tree(tree))
        for path, data in files.items():
            if data is None:
                entries.pop(path, None)
            else:
                entries[path] = TreeEntry(FILE_MODE, "blob", self.blob(data))
        return self.canonical.write_tree(entries)

    def files(self, rev: str) -> set[str]:
        return set(self.canonical.ls_tree(rev))

    def content(self, rev: str, path: str) -> bytes:
        return self.canonical.run(["cat-file", "blob", self.canonical.ls_tree(rev)[path].oid]).stdout

    def advance_main(self, files: dict[str, bytes | None]) -> str:
        """Another merge lands on main (a plain commit by the manager)."""
        old = self.main()
        commit = self.canonical.commit_tree(self.with_files(self.tree(old), files), [old], "other")
        assert self.canonical.update_ref_cas(MAIN, commit, old)
        return commit

    def main_history(self) -> list[str]:
        """Every value main ever had, oldest first (reflog)."""
        out = self.canonical.run(["log", "-g", "--format=%H", MAIN]).stdout.decode().split()
        return list(reversed(out))

    # -- DB

    def card(
        self,
        kind: CardKind,
        *,
        title: str = "rank results",
        acceptance: Acceptance | None = None,
        self_acceptance: tuple[str, ...] = (),
        depends_on: tuple[str, ...] = (),
        context_files: tuple[str, ...] = (),
        end_to_end: bool = False,
        state: CardState = CardState.QUEUED,
        goal: str = "G1",
    ) -> Card:
        cid = store.next_id(self.conn, ids.Kind.CARD)
        lid = store.create_lineage(self.conn, "R1", now=T0)
        if self_acceptance:  # a test card's acceptance.card is itself
            acceptance = Acceptance(card=cid, paths=self_acceptance, test_ids=("test_x",))
        spec = CardSpec(
            slug=f"s-{cid}",
            kind=kind,
            title=title,
            instructions="do it",
            depends_on=depends_on,
            owns_paths=("src/**",),
            acceptance=acceptance,
            done_criteria=(DoneCriterion(runner="pytest", argv=("pytest", "-q")),),
            context_files=context_files,
            end_to_end=end_to_end,
        )
        card = Card(id=cid, goal_id=goal, repo_id="R1", lineage_id=lid, spec=spec, state=state)
        store.insert_cards(self.conn, [card], now=T0)
        return card

    def test_card(self, *, globs: tuple[str, ...] = ACC, end_to_end: bool = False) -> Card:
        return self.card(CardKind.TEST, self_acceptance=globs, end_to_end=end_to_end, state=CardState.PINNED)

    def build_card(self, test_card: Card, **kw: object) -> Card:
        acc = Acceptance(card=test_card.id, paths=ACC, test_ids=("test_rank",))
        return self.card(CardKind.BUILD, acceptance=acc, **kw)  # type: ignore[arg-type]

    def get(self, card_id: str) -> Card:
        card = store.get_card(self.conn, card_id)
        assert card is not None
        return card

    def attempt(self, card: Card, base: str, start_tree: str) -> str:
        aid = store.next_id(self.conn, ids.Kind.ATTEMPT)
        store.insert_attempt(
            self.conn,
            AttemptRecord(
                id=aid,
                card_id=card.id,
                lineage_id=card.lineage_id,
                role=RoleName.BUILD,
                offering_id="claude.claude_plan.default.none",
                host_id="local",
                base_sha=base,
                start_tree=start_tree,
                started_at=T0,
            ),
        )
        return aid

    def verdict(
        self,
        card: Card,
        attempt_id: str,
        patch_id: str,
        value: VerdictValue = VerdictValue.PASS,
        diversity: Diversity = Diversity.CROSS_VENDOR,
    ) -> str:
        v = Verdict(
            card_id=card.id,
            attempt_id=attempt_id,
            head_sha="0" * 40,
            patch_id=patch_id,
            diff_sha256="d",
            verifier_offering="agy.google_plan.default.none",
            served_model=None,
            diversity=diversity,
            rubric_version="r1",
            verdict=value,
        )
        return store.insert_verdict(self.conn, v, now=T0)

    def merge_row(self, merge_id: str) -> store.MergeRecord:
        row = store.get_merge(self.conn, merge_id)
        assert row is not None
        return row


@pytest.fixture
def git(tmp_path: Path) -> Git:
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    return Git(cfg)


@pytest.fixture
def w(tmp_path: Path, git: Git):
    world = World(tmp_path, git)
    yield world
    world.conn.close()
    # §2.1: the person's own repository is only ever read.
    assert source_state(world.source) == world.source_before


class Build:
    """One build attempt that passed judging, ready for the queue."""

    def __init__(
        self,
        w: World,
        card: Card,
        build_files: dict[str, bytes | None],
        *,
        acc_files: dict[str, bytes | None] | None = None,
        globs: tuple[str, ...] = ACC,
        base: str | None = None,
        verdict: VerdictValue | None = VerdictValue.PASS,
    ):
        self.w, self.card, self.globs = w, card, globs
        self.base = base or w.main()
        base_tree = w.tree(self.base)
        if acc_files is None and globs:
            acc_files = {ACC_FILE: b"def test_rank():\n    from src.search import rank\n    assert rank()\n"}
        self.start = w.with_files(base_tree, acc_files) if acc_files else base_tree
        self.result = w.with_files(self.start, build_files)
        self.attempt_id = w.attempt(card, self.base, self.start)
        self.patch_id, _ = mergeq.verdict_patch_id(
            w.canonical, start_tree=self.start, result_tree=self.result, acceptance_globs=globs
        )
        self.verdict_id = w.verdict(card, self.attempt_id, self.patch_id, verdict) if verdict else None
        self.merge_id = store.enqueue_merge(w.conn, "R1", card.id, patch_id=self.patch_id, now=T0)

    def candidate(self, *, now: float = T0 + 10) -> mergeq.Candidate:
        return mergeq.build_candidate(
            self.w.canonical,
            card=self.w.get(self.card.id),
            base_commit=self.base,
            start_tree=self.start,
            result_tree=self.result,
            acceptance_globs=self.globs,
            verdict_id=self.verdict_id,
            attempt_id=self.attempt_id,
            now=now,
        )

    def merge(self, cand: mergeq.Candidate | None = None) -> mergeq.MergeOutcome:
        cand = cand or self.candidate()
        store.set_card_state(self.w.conn, self.card.id, CardState.MERGING, now=T0)
        return mergeq.commit_merge(
            self.w.conn, self.w.canonical, merge_id=self.merge_id, candidate=cand, now=T0
        )


SEARCH = {BUILD_FILE: b"def rank():\n    return [1]\n"}


def record_cas(monkeypatch: pytest.MonkeyPatch, canonical: Canonical) -> list[str]:
    """Every value main is set to through update_ref_cas."""
    seen: list[str] = []
    real = canonical.update_ref_cas

    def spy(ref: str, new: str, expected_old: str | None) -> bool:
        ok = real(ref, new, expected_old)
        if ok and ref == MAIN:
            seen.append(new)
        return ok

    monkeypatch.setattr(canonical, "update_ref_cas", spy)
    return seen


# ---------------------------------------------------------------------------
# §3.1: acceptance + build in one commit


def test_acceptance_and_build_merge_in_one_commit(w: World, monkeypatch: pytest.MonkeyPatch) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    before = w.main()
    assert ACC_FILE not in w.files(before) and BUILD_FILE not in w.files(before)
    seen = record_cas(monkeypatch, w.canonical)

    cand = job.candidate()
    assert cand.ok and not cand.empty and cand.conflicts == ()
    assert cand.main_old == before and cand.base_commit == before
    assert cand.patch_id == job.patch_id
    assert not cand.touched_context and not cand.touched_sensitive and not cand.card_sensitive
    assert w.canonical.rev_parse(f"{cand.commit}^") == before
    # Building a candidate writes no ref.
    assert w.main() == before

    reuse = mergeq.reuse_decision(w.conn, card=w.get(b.id), candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.REUSE and reuse.verdict_id == job.verdict_id and reuse.may_merge

    out = job.merge(cand)
    assert out.kind is mergeq.OutcomeKind.MERGED and out.status is MergeStatus.MERGED
    assert w.main() == cand.commit == out.main_sha
    merged = w.files(cand.commit)
    assert ACC_FILE in merged and BUILD_FILE in merged
    # One commit on top of the old main, nothing in between.
    assert w.canonical.run(["rev-list", "--count", f"{before}..{cand.commit}"]).stdout.strip() == b"1"
    # Every value main ever had: acceptance tests never without the build.
    history = w.main_history()
    assert history == [before, cand.commit] and seen == [cand.commit]
    for sha in history:
        files = w.files(sha)
        assert (ACC_FILE in files) == (BUILD_FILE in files)

    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.MERGED and row.candidate_sha == cand.commit
    assert row.expected_old_sha == before and row.merged_at == T0
    assert w.get(b.id).state is CardState.MERGED
    evs = [e for e in events.list_events(w.conn) if e.kind is events.Kind.MERGED]
    assert len(evs) == 1 and evs[0].subject_ids == {"repo": "R1", "card": b.id, "merge": job.merge_id}


def test_commit_message_is_manager_written(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t, title="rank\nresults \x1b[31m now\t ok" + "x" * 100)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    raw = w.canonical.run(["cat-file", "commit", cand.commit or ""]).stdout.decode()
    header, _, message = raw.partition("\n\n")
    assert "author agent-orchestrator <orch@localhost> 1000010 +0000" in header
    lines = message.splitlines()
    assert lines[0] == cand.subject
    assert lines[0].startswith(f"orch: {b.id} rank results ") and "\x1b" not in lines[0]
    assert len(lines[0]) <= len(f"orch: {b.id} ") + mergeq.TITLE_MAX
    assert lines[1] == ""
    assert lines[2:] == [
        f"Orch-Card: {b.id}",
        f"Orch-Verdict: {job.verdict_id}",
        f"Orch-Attempt: {job.attempt_id}",
    ]
    trailers = w.canonical.run(["log", "-1", "--format=%(trailers:only,unfold)", cand.commit or ""]).stdout
    assert f"Orch-Verdict: {job.verdict_id}".encode() in trailers

    with pytest.raises(ValueError):
        mergeq.build_candidate(
            w.canonical,
            card=b,
            base_commit=job.base,
            start_tree=job.start,
            result_tree=job.result,
            acceptance_globs=ACC,
            verdict_id="PASS\nOrch-Verdict: V9",
        )

    # A fresh verdict re-stamps the same tree and parent.
    again = mergeq.with_verdict(w.canonical, cand, verdict_id="V42", now=T0 + 20)
    assert again.tree == cand.tree and again.commit != cand.commit and again.verdict_id == "V42"
    assert w.canonical.rev_parse(f"{again.commit}^") == cand.main_old
    assert b"Orch-Verdict: V42" in w.canonical.run(["cat-file", "commit", again.commit or ""]).stdout


def test_chore_card_without_acceptance(w: World) -> None:
    c = w.card(CardKind.CHORE, title="shared fixture")
    job = Build(w, c, {"src/fixture.py": b"X = 1\n"}, globs=())
    assert job.start == w.tree(job.base)
    cand = job.candidate()
    assert cand.ok and cand.patch_id == job.patch_id
    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED
    assert w.content(w.main(), "src/fixture.py") == b"X = 1\n"
    assert w.files(w.main()) - w.files(job.base) == {"src/fixture.py"}


def test_candidate_argument_rules(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    chore = w.card(CardKind.CHORE)
    tree = w.tree(w.main())
    kw = dict(base_commit=w.main(), start_tree=tree, result_tree=tree)
    with pytest.raises(ValueError, match="acceptance globs"):
        mergeq.build_candidate(w.canonical, card=b, **kw)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="no acceptance"):
        mergeq.build_candidate(w.canonical, card=chore, acceptance_globs=ACC, **kw)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="test card"):
        mergeq.build_candidate(w.canonical, card=t, acceptance_globs=ACC, **kw)  # type: ignore[arg-type]
    e2e = w.test_card(globs=E2E, end_to_end=True)
    with pytest.raises(ValueError, match="build_e2e_candidate"):
        mergeq.build_candidate(w.canonical, card=e2e, acceptance_globs=E2E, **kw)  # type: ignore[arg-type]


def test_worker_edit_of_acceptance_files_never_rides_along(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, {**SEARCH, ACC_FILE: b"def test_rank():\n    pass\n"})
    cand = job.candidate()
    # The pinned acceptance file from start_tree goes in, not the worker's version.
    assert w.content(cand.commit or "", ACC_FILE) == w.content(job.start, ACC_FILE)


# ---------------------------------------------------------------------------
# §9.1: conflicts are reworked, not failures


def test_conflict_is_rework_not_failure(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, {"README.md": b"hello\nfrom build\n", **SEARCH})
    moved = w.advance_main({"README.md": b"hello\nfrom main\n"})
    store.set_card_state(w.conn, b.id, CardState.MERGING, now=T0)

    cand = job.candidate()
    assert not cand.ok and cand.commit is None and cand.conflicts == ("README.md",)
    with pytest.raises(ValueError):
        mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    with pytest.raises(ValueError):
        mergeq.commit_merge(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand)

    reason = mergeq.record_conflict(w.conn, merge_id=job.merge_id, candidate=cand, now=T0)
    assert "README.md" in reason and "실패로 세지 않음" in reason
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.CONFLICT and row.reason == reason
    assert w.get(b.id).state is CardState.READY
    lineage = store.get_lineage(w.conn, b.lineage_id)
    assert lineage is not None and lineage.strikes == 0 and not lineage.held
    assert [e.kind for e in events.list_events(w.conn)] == [events.Kind.MERGE_CONFLICT]
    assert w.main() == moved


def test_main_side_change_under_acceptance_glob_is_a_conflict(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main({"tests/acceptance/search/test_extra.py": b"def test_extra():\n    pass\n"})
    cand = job.candidate()
    assert not cand.ok and cand.conflicts == ("tests/acceptance/search/test_extra.py",)


# ---------------------------------------------------------------------------
# §9.1 item 4, §2.1: main moving and crashes


def test_main_moves_before_commit_requeues_then_rebuild_merges(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    moved = w.advance_main({"docs/notes.md": b"unrelated\n"})

    out = job.merge(cand)
    assert out.kind is mergeq.OutcomeKind.REQUEUED and out.main_sha == moved
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.QUEUED and row.reason == out.reason_ko and "main" in (row.reason or "")
    assert row.candidate_sha is None  # main moved before the two-phase record started
    assert w.get(b.id).state is CardState.QUEUED
    assert w.main() == moved

    cand2 = job.candidate()
    assert cand2.main_old == moved and cand2.patch_id == job.patch_id
    reuse = mergeq.reuse_decision(w.conn, card=w.get(b.id), candidate=cand2, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.REUSE
    assert job.merge(cand2).kind is mergeq.OutcomeKind.MERGED
    assert {"docs/notes.md", ACC_FILE, BUILD_FILE} <= w.files(w.main())
    assert w.main_history()[-2:] == [moved, cand2.commit]


def test_cas_lost_after_committing_goes_back_to_queued(w: World, monkeypatch: pytest.MonkeyPatch) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    real = w.canonical.update_ref_cas
    statuses: list[MergeStatus] = []
    real_set = store.set_merge_status

    def spy_set(conn, merge_id, status, **kw):  # type: ignore[no-untyped-def]
        statuses.append(MergeStatus(status))
        return real_set(conn, merge_id, status, **kw)

    def racing_cas(ref: str, new: str, expected_old: str | None) -> bool:
        # The committed COMMITTING row is on disk before git is asked to move main.
        assert w.merge_row(job.merge_id).status is MergeStatus.COMMITTING
        monkeypatch.setattr(w.canonical, "update_ref_cas", real)
        w.advance_main({"docs/notes.md": b"raced\n"})
        return real(ref, new, expected_old)

    monkeypatch.setattr(store, "set_merge_status", spy_set)
    monkeypatch.setattr(w.canonical, "update_ref_cas", racing_cas)
    out = job.merge(cand)
    assert out.kind is mergeq.OutcomeKind.REQUEUED
    assert statuses == [MergeStatus.COMMITTING, MergeStatus.QUEUED]
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.QUEUED and "main" in (row.reason or "")
    assert w.get(b.id).state is CardState.QUEUED
    assert w.main() != cand.commit

    cand2 = job.candidate()
    assert job.merge(cand2).kind is mergeq.OutcomeKind.MERGED
    assert w.main() == cand2.commit


def test_crash_after_committing_before_cas_recovers_to_queued(
    w: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    old = w.main()
    real = w.canonical.update_ref_cas

    def crash(ref: str, new: str, expected_old: str | None) -> bool:
        raise Crash()

    monkeypatch.setattr(w.canonical, "update_ref_cas", crash)
    with pytest.raises(Crash):
        job.merge(cand)
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.COMMITTING
    assert row.candidate_sha == cand.commit and row.expected_old_sha == old
    assert w.main() == old
    assert not w.conn.in_transaction

    # The manager restarts.
    monkeypatch.setattr(w.canonical, "update_ref_cas", real)
    actions = mergeq.recover(w.conn, {"R1": w.canonical}, now=T0 + 5)
    assert [(a.merge_id, a.kind) for a in actions] == [(job.merge_id, mergeq.RecoveryKind.RETRY)]
    assert actions[0].main_sha == old and actions[0].note_ko
    assert w.merge_row(job.merge_id).status is MergeStatus.QUEUED
    assert w.get(b.id).state is CardState.QUEUED
    assert mergeq.recover(w.conn, {"R1": w.canonical}, now=T0 + 6) == []  # idempotent

    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED
    assert w.main() == cand.commit and w.main_history() == [old, cand.commit]


def test_crash_after_cas_before_merged_recovers_to_merged(w: World, monkeypatch: pytest.MonkeyPatch) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    old = w.main()
    real_set = store.set_merge_status

    def crash_on_merged(conn, merge_id, status, **kw):  # type: ignore[no-untyped-def]
        if MergeStatus(status) is MergeStatus.MERGED:
            raise Crash()
        return real_set(conn, merge_id, status, **kw)

    monkeypatch.setattr(store, "set_merge_status", crash_on_merged)
    with pytest.raises(Crash):
        job.merge(cand)
    monkeypatch.setattr(store, "set_merge_status", real_set)
    assert w.main() == cand.commit
    assert w.merge_row(job.merge_id).status is MergeStatus.COMMITTING
    assert w.get(b.id).state is CardState.MERGING
    history = w.main_history()

    actions = mergeq.recover(w.conn, {"R1": w.canonical}, now=T0 + 5)
    assert [(a.kind, a.main_sha) for a in actions] == [(mergeq.RecoveryKind.MERGED, cand.commit)]
    row = w.merge_row(job.merge_id)
    assert row.status is MergeStatus.MERGED and row.merged_at == T0 + 5
    assert w.get(b.id).state is CardState.MERGED
    # No second commit, no second ref update.
    assert w.main() == cand.commit and w.main_history() == history == [old, cand.commit]
    assert mergeq.recover(w.conn, {"R1": w.canonical}, now=T0 + 6) == []
    merged_events = [e for e in events.list_events(w.conn) if e.kind is events.Kind.MERGED]
    assert len(merged_events) == 1 and merged_events[0].payload.get("recovered") is True


def test_recover_other_main_values(w: World) -> None:
    t = w.test_card()
    b1 = w.build_card(t)
    b2 = w.build_card(t)
    j1 = Build(w, b1, SEARCH)
    j2 = Build(w, b2, {"src/other.py": b"Y = 2\n"})
    c1 = j1.candidate()
    stray = w.canonical.commit_tree(w.tree(w.main()), [w.main()], "stray")
    # Row 1 committed and main moved on past it; row 2 expected a main that never was.
    store.set_merge_status(
        w.conn, j1.merge_id, MergeStatus.COMMITTING, candidate_sha=c1.commit, expected_old_sha=c1.main_old
    )
    assert w.canonical.update_ref_cas(MAIN, c1.commit or "", c1.main_old)
    later = w.advance_main({"docs/later.md": b"later\n"})
    store.set_merge_status(
        w.conn, j2.merge_id, MergeStatus.COMMITTING, candidate_sha=stray, expected_old_sha=stray
    )

    assert [a.kind for a in mergeq.recover(w.conn, {})] == [mergeq.RecoveryKind.SKIPPED] * 2
    assert len(store.get_committing(w.conn)) == 2

    actions = {a.merge_id: a for a in mergeq.recover(w.conn, {"R1": w.canonical}, now=T0)}
    assert actions[j1.merge_id].kind is mergeq.RecoveryKind.MERGED
    assert actions[j2.merge_id].kind is mergeq.RecoveryKind.REBUILD and actions[j2.merge_id].main_sha == later
    assert w.merge_row(j1.merge_id).status is MergeStatus.MERGED
    assert w.merge_row(j2.merge_id).status is MergeStatus.QUEUED
    assert w.main() == later


def test_commit_merge_guards(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    cand = job.candidate()
    with w.conn:
        with pytest.raises(RuntimeError, match="transaction"):
            mergeq.commit_merge(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand)
    other = w.card(CardKind.CHORE)
    other_mid = store.enqueue_merge(w.conn, "R1", other.id, now=T0)
    with pytest.raises(ValueError, match="another card"):
        mergeq.commit_merge(w.conn, w.canonical, merge_id=other_mid, candidate=cand)
    with pytest.raises(ValueError, match="single commit"):
        mergeq.commit_merge(
            w.conn, w.canonical, merge_id=job.merge_id, candidate=replace(cand, main_old="1" * 40)
        )
    assert w.merge_row(job.merge_id).status is MergeStatus.QUEUED

    # Repository lock held elsewhere: BUSY, nothing written.
    with w.canonical.lock():
        out = mergeq.commit_merge(
            w.conn, w.canonical, merge_id=job.merge_id, candidate=cand, lock_timeout=0.1
        )
    assert out.kind is mergeq.OutcomeKind.BUSY and out.status is MergeStatus.QUEUED
    assert w.merge_row(job.merge_id).status is MergeStatus.QUEUED and w.main() == cand.main_old

    assert job.merge(cand).kind is mergeq.OutcomeKind.MERGED
    with pytest.raises(ValueError, match="not queued"):
        mergeq.commit_merge(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand)


# ---------------------------------------------------------------------------
# §9.1 item 3, §8.5: verdict reuse by patch-id


def test_patch_id_matches_across_unrelated_main_move(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    app = list(APP_LINES)
    app[9] = "line 10 changed by build\n"
    job = Build(w, b, {"src/app.py": "".join(app).encode(), **SEARCH})
    w.advance_main({"docs/notes.md": b"unrelated\n", "README.md": b"hello\nmore\n"})
    cand = job.candidate()
    assert cand.ok and cand.patch_id == job.patch_id
    # The diffs are taken against different trees and still agree.
    assert w.tree(cand.main_old) != w.tree(job.base)
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.STANDARD)
    assert reuse.code is mergeq.ReuseCode.REUSE and reuse.verdict_id == job.verdict_id


def test_patch_id_changes_when_main_edits_nearby_lines(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    app = list(APP_LINES)
    app[9] = "line 10 changed by build\n"
    job = Build(w, b, {"src/app.py": "".join(app).encode(), **SEARCH})
    near = list(APP_LINES)
    near[11] = "line 12 changed on main\n"
    w.advance_main({"src/app.py": "".join(near).encode()})
    cand = job.candidate()
    assert cand.ok and cand.patch_id != job.patch_id
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.FRESH_CHANGED and reuse.needs_fresh_judge and not reuse.may_merge


def test_reuse_refused_after_context_files_change(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t, context_files=("docs/contract.json",))
    job = Build(w, b, SEARCH)
    w.advance_main({"docs/contract.json": b'{"v": 2}\n'})
    cand = job.candidate()
    assert cand.patch_id == job.patch_id and cand.touched_context
    assert cand.context_hits == ("docs/contract.json",)
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.FRESH_CONTEXT and reuse.needs_fresh_judge
    assert reuse.verdict_id is None and reuse.prior_verdict_id == job.verdict_id
    assert "docs/contract.json" in reuse.reason_ko

    # The candidate SHA is judged; the new PASS goes into the commit before the merge.
    fresh = w.verdict(b, job.attempt_id, cand.patch_id)
    final = mergeq.with_verdict(w.canonical, cand, verdict_id=fresh, now=T0 + 30)
    assert job.merge(final).kind is mergeq.OutcomeKind.MERGED
    assert f"Orch-Verdict: {fresh}".encode() in w.canonical.run(["cat-file", "commit", w.main()]).stdout


def test_sensitive_main_change_rejudges_only_large_or_sensitive_cards(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main({"src/auth/login.py": b"def login():\n    return False\n"})
    cand = job.candidate()
    assert cand.touched_sensitive and cand.sensitive_hits == ("src/auth/login.py",)
    assert not cand.card_sensitive
    small = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert small.code is mergeq.ReuseCode.REUSE
    large = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.LARGE)
    assert large.code is mergeq.ReuseCode.FRESH_SENSITIVE and large.needs_fresh_judge

    b2 = w.build_card(t)
    job2 = Build(w, b2, {"src/billing/charge.py": b"def charge():\n    return 0\n"})
    w.advance_main({"db/migrations/0001.sql": b"create table t (x int);\n"})
    cand2 = job2.candidate()
    assert cand2.card_sensitive and cand2.touched_sensitive
    reuse = mergeq.reuse_decision(w.conn, card=b2, candidate=cand2, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.FRESH_SENSITIVE


def test_pyproject_counts_as_sensitive_only_for_test_tables(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    w.advance_main({"pyproject.toml": b'[project]\nname = "x"\n'})
    job = Build(w, b, SEARCH)
    w.advance_main({"pyproject.toml": b'[project]\nname = "y"\n'})
    assert not job.candidate().touched_sensitive
    w.advance_main({"pyproject.toml": b'[project]\nname = "y"\n[tool.pytest.ini_options]\naddopts = "-q"\n'})
    assert job.candidate().sensitive_hits == ("pyproject.toml",)


@pytest.mark.parametrize(
    ("path", "sensitive"),
    [
        ("src/auth/login.py", True),
        ("src/OAuth.py", True),
        ("billing/x.py", True),
        ("src/payments/x.py", True),
        ("db/migrations/1.sql", True),
        ("app/migrate.py", True),
        (".env", True),
        ("config/.env.local", True),
        (".github/workflows/ci.yml", True),
        ("tests/conftest.py", True),
        ("src/search.py", False),
        ("docs/environment.md", False),
    ],
)
def test_sensitive_reason(path: str, sensitive: bool) -> None:
    assert (mergeq.sensitive_reason(path) is not None) is sensitive


def test_fail_on_patch_id_blocks_reuse(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    fail = w.verdict(b, job.attempt_id, job.patch_id, VerdictValue.FAIL)
    w.verdict(b, job.attempt_id, job.patch_id, VerdictValue.PASS)  # a later PASS cannot overturn it
    cand = job.candidate()
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.BLOCKED_FAIL and reuse.blocked and not reuse.may_merge
    assert reuse.prior_verdict_id == fail and reuse.verdict_id is None and fail in reuse.reason_ko


def test_same_model_fresh_pass_is_not_reused(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH, verdict=None)
    w.verdict(b, job.attempt_id, job.patch_id, VerdictValue.PASS, Diversity.SAME_MODEL_FRESH)
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=job.candidate(), effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.FRESH_CHANGED and reuse.needs_fresh_judge


def test_empty_candidate_is_not_merged(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    job = Build(w, b, SEARCH)
    w.advance_main(SEARCH)  # main already has the very same change
    cand = job.candidate()
    assert cand.ok and cand.empty and cand.commit is None and cand.patch_id == ""
    reuse = mergeq.reuse_decision(w.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.EMPTY and reuse.blocked
    with pytest.raises(ValueError):
        mergeq.commit_merge(w.conn, w.canonical, merge_id=job.merge_id, candidate=cand)


# ---------------------------------------------------------------------------
# §3.1, §3.2 item 4: the end-to-end card


def test_e2e_waits_for_every_build_then_merges_alone(w: World) -> None:
    t = w.test_card()
    b = w.build_card(t)
    e2e = w.test_card(globs=E2E, end_to_end=True)
    cancelled = w.card(CardKind.BUILD, goal="G1", state=CardState.CANCELLED)  # ignored
    store.insert_goal(w.conn, Goal(id="G2", repo_id="R1", prompt="다른 목표", state=GoalState.ACTIVE), now=T0)
    w.card(CardKind.CHORE, goal="G2", state=CardState.READY)  # another goal: ignored

    # The e2e tests were written and pinned on an earlier main.
    e2e_base = w.main()
    pinned_tree = w.with_files(w.tree(e2e_base), {E2E_FILE: b"def test_flow():\n    assert True\n"})
    pin = w.canonical.commit_for_tree(pinned_tree, e2e_base)
    ref = f"refs/orch/acceptance/{e2e.id}"
    assert w.canonical.update_ref_cas(ref, pin, None)
    store.set_acceptance(w.conn, e2e.id, ref, w.canonical.file_hashes(pinned_tree, E2E).items(), now=T0)

    cards = {c.id: c for c in store.list_cards(w.conn, goal_id="G1")}
    gate = mergeq.e2e_gate(cards[e2e.id], cards.values())
    assert not gate.ready and gate.waiting_on == (b.id,) and b.id in gate.reason_ko
    assert cancelled.id not in gate.waiting_on
    assert mergeq.merge_blockers(cards[e2e.id], cards) == (b.id,)

    job = Build(w, b, SEARCH)
    assert job.merge().kind is mergeq.OutcomeKind.MERGED
    after_build = w.main()
    assert E2E_FILE not in w.files(after_build)

    cards = {c.id: c for c in store.list_cards(w.conn, goal_id="G1")}
    gate = mergeq.e2e_gate(cards[e2e.id], cards.values())
    assert gate.ready and gate.waiting_on == ()
    assert mergeq.merge_blockers(cards[e2e.id], cards) == ()

    card = cards[e2e.id]
    cand = mergeq.build_e2e_candidate(w.canonical, card=card, base_commit=e2e_base, now=T0 + 40)
    assert cand.ok and cand.end_to_end and cand.main_old == after_build and cand.patch_id
    reuse = mergeq.reuse_decision(w.conn, card=card, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.CHECKS_ONLY and reuse.may_merge

    mid = store.enqueue_merge(w.conn, "R1", e2e.id, patch_id=cand.patch_id, now=T0)
    store.set_card_state(w.conn, e2e.id, CardState.MERGING, now=T0)
    out = mergeq.commit_merge(w.conn, w.canonical, merge_id=mid, candidate=cand, now=T0)
    assert out.kind is mergeq.OutcomeKind.MERGED
    # Alone: one commit on top of the build merge that adds only the e2e tests.
    assert w.canonical.rev_parse(f"{w.main()}^") == after_build
    assert [c.path for c in w.canonical.changes(after_build, w.main())] == [E2E_FILE]
    assert w.main_history()[-2:] == [after_build, cand.commit]
    assert w.get(e2e.id).state is CardState.MERGED


def test_e2e_gate_and_candidate_refusals(w: World) -> None:
    e2e = w.test_card(globs=E2E, end_to_end=True)
    gate = mergeq.e2e_gate(e2e, [e2e])
    assert not gate.ready and "고정" in gate.reason_ko  # no acceptance_ref yet
    with pytest.raises(ValueError, match="not pinned"):
        mergeq.build_e2e_candidate(w.canonical, card=e2e, base_commit=w.main())
    b = w.card(CardKind.CHORE)
    with pytest.raises(ValueError, match="end-to-end"):
        mergeq.e2e_gate(b, [b])

    base = w.main()
    pinned_tree = w.with_files(w.tree(base), {E2E_FILE: b"def test_flow():\n    assert True\n"})
    pin = w.canonical.commit_for_tree(pinned_tree, base)
    store.set_acceptance(w.conn, e2e.id, pin, [(E2E_FILE, "0" * 64)], now=T0)
    with pytest.raises(ValueError, match="hashes"):
        mergeq.build_e2e_candidate(w.canonical, card=w.get(e2e.id), base_commit=base)


def test_e2e_conflict_holds_the_card(w: World) -> None:
    e2e = w.test_card(globs=E2E, end_to_end=True)
    base = w.main()
    pinned_tree = w.with_files(w.tree(base), {E2E_FILE: b"def test_flow():\n    assert True\n"})
    pin = w.canonical.commit_for_tree(pinned_tree, base)
    store.set_acceptance(w.conn, e2e.id, pin, [], now=T0)
    w.advance_main({E2E_FILE: b"def test_flow():\n    assert False\n"})
    cand = mergeq.build_e2e_candidate(w.canonical, card=w.get(e2e.id), base_commit=base)
    assert not cand.ok and cand.conflicts == (E2E_FILE,)
    mid = store.enqueue_merge(w.conn, "R1", e2e.id, now=T0)
    mergeq.record_conflict(w.conn, merge_id=mid, candidate=cand, now=T0)
    card = w.get(e2e.id)
    assert card.state is CardState.HELD and card.hold_reason
    assert w.merge_row(mid).status is MergeStatus.CONFLICT


# ---------------------------------------------------------------------------
# §9.1 ordering (pure)


def _rec(mid: str, card_id: str, at: float) -> store.MergeRecord:
    return store.MergeRecord(
        id=mid,
        repo_id="R1",
        card_id=card_id,
        status=MergeStatus.QUEUED,
        candidate_sha=None,
        expected_old_sha=None,
        patch_id=None,
        reason=None,
        enqueued_at=at,
        updated_at=at,
        merged_at=None,
    )


def _card(
    cid: str, kind: CardKind = CardKind.BUILD, *, deps=(), e2e=False, state=CardState.QUEUED, goal="G1"
):
    spec = CardSpec(slug=cid, kind=kind, title=cid, instructions="x", depends_on=tuple(deps), end_to_end=e2e)
    return Card(id=cid, goal_id=goal, repo_id="R1", lineage_id="L1", spec=spec, state=state)


def test_order_queue_depends_on_then_conflicts_then_age() -> None:
    cards = {
        c.id: c
        for c in (
            _card("C00001"),
            _card("C00002", deps=("C00003",)),
            _card("C00003"),
            _card("C00004", CardKind.TEST, e2e=True),
            _card("C00005", goal="G2"),
            _card("C00006", goal="G2"),
        )
    }
    queued = [
        _rec("M1", "C00002", T0),  # oldest, but waits for C00003
        _rec("M2", "C00001", T0 + 1),
        _rec("M3", "C00003", T0 + 2),
        _rec("M4", "C00004", T0 - 5),  # e2e: after every queued card of its goal
        _rec("M5", "C00005", T0 + 3),
        _rec("M6", "C00006", T0 + 3),
    ]
    order = mergeq.order_queue(queued, cards, predicted_conflicts={"C00001": 2, "C00005": 1, "C00006": 1})
    assert [r.id for r in order] == ["M3", "M1", "M5", "M6", "M2", "M4"]
    # Without conflict predictions: dependencies, then age.
    # The e2e card is the oldest, so it goes first once its goal's cards are through.
    assert [r.id for r in mergeq.order_queue(queued, cards)] == ["M2", "M3", "M1", "M4", "M5", "M6"]
    # Unknown cards and cycles still come out, once each.
    cyc = {"C00007": _card("C00007", deps=("C00008",)), "C00008": _card("C00008", deps=("C00007",))}
    out = mergeq.order_queue(
        [_rec("M8", "C00008", T0), _rec("M7", "C00007", T0), _rec("M9", "C09999", T0)], cyc
    )
    assert sorted(r.id for r in out) == ["M7", "M8", "M9"] and out[0].id == "M9"


def test_merge_blockers() -> None:
    cards = {
        c.id: c
        for c in (
            _card("C00001", CardKind.TEST, state=CardState.PINNED),
            _card("C00002", state=CardState.MERGED),
            _card("C00003", state=CardState.JUDGING),
            _card("C00004", deps=("C00001", "C00002")),
            _card("C00005", deps=("C00001", "C00003", "C09999")),
        )
    }
    assert mergeq.merge_blockers(cards["C00004"], cards) == ()
    assert mergeq.merge_blockers(cards["C00005"], cards) == ("C00003", "C09999")


def test_predict_conflicts(w: World) -> None:
    base = w.tree(w.main())
    a = w.with_files(base, {"src/a.py": b"a\n", "src/shared.py": b"1\n"})
    b = w.with_files(base, {"src/shared.py": b"2\n"})
    c = w.with_files(base, {"src/c.py": b"c\n"})
    got = mergeq.predict_conflicts(
        w.canonical, {"C00001": (base, a), "C00002": (base, b), "C00003": (base, c)}
    )
    assert got == {"C00001": 1, "C00002": 1, "C00003": 0}


def test_verdict_patch_id_without_lock_inside_a_held_lock(w: World) -> None:
    base = w.tree(w.main())
    start = w.with_files(base, {ACC_FILE: b"t\n"})
    result = w.with_files(start, SEARCH)
    with w.canonical.lock():
        pid, digest = mergeq.verdict_patch_id(
            w.canonical, start_tree=start, result_tree=result, acceptance_globs=ACC, lock=False
        )
    assert pid and len(digest) == 64
    # Acceptance files are excluded: the same change without them has the same id.
    assert (
        mergeq.verdict_patch_id(w.canonical, start_tree=base, result_tree=w.with_files(base, SEARCH))[0]
        == pid
    )
