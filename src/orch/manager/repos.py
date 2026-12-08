"""Repositories, cards and per-card facts the manager keeps (DESIGN §2.1, §2.2, §3.1, §7.1).

Read helpers take a connection (the manager's own, or a read-only one); the
write helpers run inside the caller's ``with conn:`` on the main thread.
"""

from __future__ import annotations

import os
from collections.abc import Iterable, Mapping, Sequence
from pathlib import Path
from typing import Any

from orch import acceptance, ids
from orch.gitops import Canonical, CommitIdentity, Git
from orch.model import AttemptRecord, Card, CardKind, CardState, DoneCriterion, Expect, MergeStatus
from orch.paths import Paths
from orch.store import repo as store
from orch.store.db import Connection
from orch.types import Outcome

#: P1a-DEFAULT: the repo's full test command until the person sets another (§8.1 item 4).
DEFAULT_FULL_TEST = DoneCriterion(runner="pytest", argv=("pytest", "-q"))
#: P1a-DEFAULT: the canonical repository always uses this branch as "main" (§2.1, §9.1).
MAIN_BRANCH = "main"
MAIN_REF = f"refs/heads/{MAIN_BRANCH}"
WIP_REF_PREFIX = "refs/orch/wip/"

#: Card states in which a card holds its paths and lineage (no other card of the
#: same lineage or with overlapping paths may start, W1-C note).
ACTIVE_STATES = (
    CardState.RUNNING,
    CardState.CHECKING,
    CardState.RED_CHECK,
    CardState.JUDGING,
    CardState.QUEUED,
    CardState.MERGING,
)


# --------------------------------------------------------------------------- kv keys


def kv_integrity(repo_id: str) -> str:
    return f"repo:{repo_id}:integrity"


def kv_full_test(repo_id: str) -> str:
    return f"repo:{repo_id}:full_test"


def kv_handoff(card_id: str) -> str:
    return f"card:{card_id}:handoff"


def kv_checks(card_id: str) -> str:
    return f"card:{card_id}:check_summary"


def kv_pc_streak(card_id: str) -> str:
    return f"card:{card_id}:pass_conditional"


def kv_judge_target(card_id: str) -> str:
    return f"card:{card_id}:judge_target"


def kv_infra(card_id: str) -> str:
    return f"card:{card_id}:infra_streak"


# --------------------------------------------------------------------------- criteria JSON


def criterion_to_json(c: DoneCriterion) -> dict[str, Any]:
    e = c.expect
    return {
        "runner": c.runner,
        "argv": list(c.argv),
        "expect": {"tests_min": e.tests_min, "failed": e.failed, "skipped": e.skipped},
    }


def criterion_from_json(d: Mapping[str, Any] | None) -> DoneCriterion | None:
    if not isinstance(d, Mapping):
        return None
    e = d.get("expect") or {}
    return DoneCriterion(
        runner=str(d["runner"]),
        argv=tuple(str(a) for a in d["argv"]),
        expect=Expect(
            tests_min=int(e.get("tests_min", Expect().tests_min)),
            failed=int(e.get("failed", Expect().failed)),
            skipped=int(e.get("skipped", Expect().skipped)),
        ),
    )


# --------------------------------------------------------------------------- canonical repos


class Canonicals:
    """``Canonical`` per repo id, built from the stored canonical path.

    ``identity``: author and committer of the commits that land on branches (merge
    commits on main); None is ``gitops.DEFAULT_IDENTITY``. The manager sets the one
    setup stored (owner decision 4) at start, before any git call.
    """

    def __init__(self, paths: Paths, *, identity: CommitIdentity | None = None) -> None:
        self.paths = paths
        self._identity = identity
        self._git: Git | None = None
        self._cache: dict[str, Canonical] = {}

    @property
    def identity(self) -> CommitIdentity | None:
        return self._identity

    def set_identity(self, identity: CommitIdentity | None) -> None:
        """Commit as ``identity`` from now on (the cached ``Git`` and canonicals are rebuilt)."""
        if identity != self._identity:
            self._identity = identity
            self._git = None
            self._cache.clear()

    @property
    def git(self) -> Git:
        if self._git is None:
            self._git = Git(self.paths.git_config, identity=self._identity)
        return self._git

    def get(self, conn: Connection, repo_id: str) -> Canonical:
        c = self._cache.get(repo_id)
        if c is None:
            row = store.get_repo(conn, repo_id)
            if row is None:
                raise KeyError(f"repo {repo_id} not found")
            c = Canonical(self.git, row.canonical_path)
            self._cache[repo_id] = c
        return c

    def all(self, conn: Connection) -> dict[str, Canonical]:
        return {r.id: self.get(conn, r.id) for r in store.list_repos(conn)}


def insert_lineage(
    conn: Connection,
    lineage_id: str,
    repo_id: str,
    *,
    owns_paths: Iterable[str],
    test_ids: Iterable[str],
    now: float,
) -> None:
    """A lineage with an id issued by ``cards.intake`` (store.create_lineage issues its own)."""
    ids.parse_id(lineage_id, ids.Kind.LINEAGE)
    conn.execute(
        "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at) "
        "VALUES (?, ?, ?, ?, ?, ?)",
        (lineage_id, repo_id, store.dumps(list(owns_paths)), store.dumps(list(test_ids)), now, now),
    )


def source_repo_path(raw: str) -> Path | None:
    """The person's repository as a real absolute path, or None when it is not a git work tree."""
    p = Path(os.path.realpath(raw))
    if not p.is_dir() or not (p / ".git").exists():
        return None
    return p


def _dir_id(p: Path) -> tuple[int, int] | None:
    try:
        st = os.stat(p)
    except OSError:
        return None
    return st.st_dev, st.st_ino


def _ids_up(p: Path) -> set[tuple[int, int]]:
    """(st_dev, st_ino) of ``p`` and of each of its ancestors that exists."""
    return {i for i in (_dir_id(q) for q in (p, *p.parents)) if i is not None}


def private_root_clash(source: Path, paths: Paths) -> bool:
    """DN-37 (§9.3, §19.1): the source repo is one of orch's private roots, holds one, or
    sits inside one. Workers would then see orch's state through the repository.

    Compared by path and by directory identity: realpath keeps the typed case, so on a
    case-insensitive volume (the macOS default) ``/users/x`` and ``/Users/x`` are one
    directory under two strings."""
    src = Path(os.path.realpath(source))
    src_id, src_up = _dir_id(src), _ids_up(src)
    for root in (paths.config_root, paths.state_root):
        r = Path(os.path.realpath(root))
        if src.is_relative_to(r) or r.is_relative_to(src):
            return True
        r_id = _dir_id(r)
        if (r_id is not None and r_id in src_up) or (src_id is not None and src_id in _ids_up(r)):
            return True
    return False


# --------------------------------------------------------------------------- card facts


def last_success(conn: Connection, card_id: str) -> AttemptRecord | None:
    """The newest attempt of the card that ended ``succeeded`` with a collected tree."""
    for a in reversed(store.list_attempts_for_card(conn, card_id)):
        if a.outcome is Outcome.SUCCEEDED and a.result_tree:
            return a
    return None


def build_cards_of(test_card: Card, repo_cards: Sequence[Card]) -> list[Card]:
    """Build cards whose acceptance tests the test card writes."""
    return [
        c
        for c in repo_cards
        if c.spec.kind is CardKind.BUILD
        and c.spec.acceptance is not None
        and c.spec.acceptance.card == test_card.id
        and c.state is not CardState.CANCELLED
    ]


def test_card_paths(card: Card, repo_cards: Sequence[Card]) -> tuple[str, ...]:
    """AP(T): the test card's own acceptance paths and those of its build cards (§3.1)."""
    out: list[str] = []
    if card.spec.acceptance is not None:
        out += card.spec.acceptance.paths
    for b in build_cards_of(card, repo_cards):
        out += b.spec.acceptance.paths  # type: ignore[union-attr]
    if not out:
        # P1a-DEFAULT: a test card no build card points at pins its own paths.
        out += card.spec.owns_paths
    return tuple(dict.fromkeys(out))


def test_card_ids(card: Card, repo_cards: Sequence[Card]) -> tuple[str, ...]:
    """Every test id the build cards (or the card itself) expect of a test card."""
    out: list[str] = []
    if card.spec.acceptance is not None:
        out += card.spec.acceptance.test_ids
    for b in build_cards_of(card, repo_cards):
        out += b.spec.acceptance.test_ids  # type: ignore[union-attr]
    return tuple(dict.fromkeys(out))


def goal_acceptance(goal_cards: Sequence[Card]) -> tuple[tuple[str, ...], tuple[str, ...]]:
    """Every acceptance glob and test id of a goal (nonexec and static rules, §8.1)."""
    globs: list[str] = []
    tids: list[str] = []
    for c in goal_cards:
        if c.state is CardState.CANCELLED or c.spec.acceptance is None:
            continue
        globs += c.spec.acceptance.paths
        tids += c.spec.acceptance.test_ids
    return tuple(dict.fromkeys(globs)), tuple(dict.fromkeys(tids))


def load_card_pin(canonical: Canonical, card: Card, repo_cards: Sequence[Card]) -> acceptance.Pin | None:
    """The pin of a test card from its ref and the hashes stored on the card."""
    if not card.acceptance_ref:
        return None
    return acceptance.load_pin(
        canonical,
        card_id=card.id,
        acceptance_paths=test_card_paths(card, repo_cards),
        file_hashes=dict(card.acceptance_hashes),
    )


def goal_build_merges(
    conn: Connection, canonical: Canonical, card: Card, attempt_base: str
) -> tuple[tuple[str, str], ...]:
    """(build card id, main just before its merge) for each build card of ``card``'s goal
    whose merge is in ``attempt_base``'s history, in merge order; empty when none is.

    Read from the MERGED merge rows (§2.1): ``expected_old_sha`` is main before the
    merge, ``candidate_sha`` the commit main moved to. A row without both (closed as
    already in main, DN-35: main did not move) or whose commit main never reached (a
    stale candidate) is skipped. Read-only git; the caller needs no lock.
    """
    rows = conn.execute(
        "SELECT m.card_id, m.candidate_sha, m.expected_old_sha FROM merges m "
        "JOIN cards c ON c.id = m.card_id "
        "WHERE c.goal_id = ? AND c.kind = ? AND m.status = ? "
        "AND m.candidate_sha IS NOT NULL AND m.expected_old_sha IS NOT NULL "
        "ORDER BY m.merged_at, m.rowid",
        (card.goal_id, CardKind.BUILD.value, MergeStatus.MERGED.value),
    ).fetchall()
    out: list[tuple[str, str]] = []
    for r in rows:
        res = canonical.run(["merge-base", "--is-ancestor", r["candidate_sha"], attempt_base], ok=(0, 1, 128))
        if res.returncode == 0:
            out.append((r["card_id"], r["expected_old_sha"]))
    return tuple(out)


def goal_pre_build_base(conn: Connection, canonical: Canonical, card: Card, attempt_base: str) -> str | None:
    """The main commit just before the first build card of ``card``'s goal reached main,
    when that merge is in ``attempt_base``'s history; None when no build of the goal had
    merged by then (the attempt base itself has none of the goal's build work).
    :func:`goal_build_merges`."""
    merges = goal_build_merges(conn, canonical, card, attempt_base)
    return merges[0][1] if merges else None


def undo_builds(canonical: Canonical, attempt_base: str, undo: Sequence[tuple[Sequence[str], str]]) -> str:
    """The tree of ``attempt_base`` with, for each ``(owns_paths, before)`` of ``undo`` (in
    merge order), the paths under ``owns_paths`` taken from ``before``, the main just
    before that build merged. Applied latest merge first, so where two builds own the
    same paths the earlier build's ``before`` wins. Every other path stays as on the
    attempt base: other goals' work and the goal's own chore and plan cards."""
    tree = canonical.tree_of(attempt_base)
    for globs, before in reversed(list(undo)):
        if globs:
            tree = canonical.overlay(tree, canonical.tree_of(before), globs)
    return tree


def e2e_red_base(
    conn: Connection, canonical: Canonical, card: Card, attempt_base: str, repo_cards: Sequence[Card]
) -> str | None:
    """The tree the end-to-end ``card``'s red check runs on (§3.2 item 6) when a build card
    of its goal is already in ``attempt_base``: that base with the goal's build work
    undone (:func:`undo_builds` over :func:`goal_build_merges`, each build's
    ``owns_paths``); None when no build of the goal is in it (the attempt base is used).

    P1a-DEFAULT (§3.2 item 6, 2026-12-08): on the attempt base the build already makes the
    end-to-end tests pass, so every retry that starts after a build merged would be
    refused as vacuous. Only the builds' ``owns_paths`` go back: the pinned acceptance
    tests stay (their own red check showed they collect without the build), and so does
    every file another goal or a chore of this goal merged, so other goals' tests under
    a shared end-to-end directory still collect and the U7 rule still sees them. A later
    change by another goal to a file a build owns is undone too.
    """
    merges = goal_build_merges(conn, canonical, card, attempt_base)
    if not merges:
        return None
    owns = {c.id: tuple(c.spec.owns_paths) for c in repo_cards}
    return undo_builds(canonical, attempt_base, [(owns.get(cid, ()), before) for cid, before in merges])


def deps_ready(card: Card, by_id: Mapping[str, Card]) -> bool:
    """WAITING -> READY dependency rule (§3.1, §9.1).

    A dependency counts when MERGED; a non-e2e test card counts once PINNED. A
    build card also needs its acceptance test card pinned (its start tree carries
    the pinned tests).
    """
    deps = list(card.spec.depends_on)
    if card.spec.kind is CardKind.BUILD and card.spec.acceptance is not None:
        deps.append(card.spec.acceptance.card)
    for dep_id in deps:
        dep = by_id.get(dep_id)
        if dep is None:
            return False
        if dep.state is CardState.MERGED:
            continue
        if dep.spec.kind is CardKind.TEST and not dep.spec.end_to_end and dep.state is CardState.PINNED:
            continue
        return False
    return True
