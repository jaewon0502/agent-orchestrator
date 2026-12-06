"""Per-repository serial merge queue (DESIGN §9.1) with the §2.1 two-phase record.

Commit model (§3.1, §9.1 item 1):

- ``B`` is the main commit a build attempt started from. ``start_tree`` is B's
  tree plus the pinned acceptance files (for chore/plan cards: B's tree), and
  ``result_tree`` is the collected worker tree (§7.1 R1).
- ``S = commit_for_tree(start_tree, B)`` and ``W = commit_for_tree(result_tree, S)``.
  The candidate tree is ``merge-tree`` with base B, ours = main now, theirs = W,
  so the acceptance tests and the build change land in ONE candidate commit and
  a red acceptance test never reaches ``main`` alone.
- The candidate commit has the current main as its only parent (squash) and a
  manager-written message: ``orch: <card id> <title>`` plus ``Orch-Card``,
  ``Orch-Verdict`` and ``Orch-Attempt`` trailers. No worker-written text other
  than the card title as stored goes into it.
- The goal-wide end-to-end acceptance card (§3.2 item 4) is merged alone, after
  every build card of its goal: its candidate is the pinned acceptance files
  merged onto main the same way.

patch-id (§9.1 item 3): at verdict time ``patch_id(diff(start_tree -> result_tree))``,
at queue time ``patch_id(diff(main tree -> candidate tree))``, both with the
acceptance globs excluded (``verdict_patch_id`` and the candidate builders use
the same code), so they agree when main moved only in unrelated files. Verdicts are
matched on ``gitops.content_id`` of the same diffs (whitespace-exact, independent of the
git version and of the base); ``patch_id`` only for verdict rows made before it.

Threading (P1a manager model): ``build_candidate``, ``build_e2e_candidate``,
``with_verdict``, ``verdict_patch_id`` and ``predict_conflicts`` only touch git
and may run in worker threads; they never open or write the DB. Git writes run
under ``canonical.lock()``. ``reuse_decision``, ``record_conflict``,
``commit_merge`` and ``recover`` use the manager's connection and run on the
manager's main thread. ``order_queue``, ``merge_blockers`` and ``e2e_gate`` are
pure.

Card states (P1a-DEFAULT: owned here, not by the manager): functions that move
a merge row also move the card in the same transaction, so a crash never leaves
the two apart (``commit_merge``: MERGED or back to QUEUED; ``recover``: the
same; ``record_conflict``: READY for rework). The manager does not set those
card states itself.
"""

from __future__ import annotations

import hashlib
import heapq
import re
import time
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, replace
from enum import StrEnum

from orch import events, ids, protected
from orch.gitops import (
    DEFAULT_LOCK_TIMEOUT,
    GITLINK_MODE,
    Canonical,
    Change,
    GitError,
    RepoLockTimeout,
    TreeEntry,
    content_id,
    matches_any,
)
from orch.model import Card, CardKind, CardState, HoldFingerprint, HoldKind, MergeStatus, Size
from orch.session import clean_text
from orch.store import repo as store
from orch.store.db import Connection

MAIN_REF = "refs/heads/main"
_OID_RE = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}")

#: P1a-DEFAULT: the card title in the commit subject is cut to this many characters.
TITLE_MAX = 72
#: P1a-DEFAULT: how long the main thread waits for the repository lock in
#: ``commit_merge`` / ``recover`` before giving up for this tick (BUSY). Worker
#: threads (collector, archive) can hold the lock for minutes; the main thread
#: must not stall behind them.
COMMIT_LOCK_TIMEOUT = 5.0
#: Paths quoted in a reason shown to the person.
REASON_PATHS_MAX = 5

#: §8.3 sensitive paths: auth, billing, payment, migrations, CI, .env*, protected
#: files. P1a-DEFAULT: a path is sensitive when any segment contains one of
#: these words (casefolded; "author" also matches, the strict side), when its
#: name starts with ".env", or when ``protected.is_protected`` names it (CI
#: configs are in that list). Should be shared with orch.sizing (§8.3) once both exist.
SENSITIVE_WORDS = ("auth", "billing", "payment", "migration", "migrate")


# ---------------------------------------------------------------------------
# Records


@dataclass(frozen=True, kw_only=True)
class Candidate:
    """One candidate merge commit on top of the current main (§9.1 item 1)."""

    card_id: str
    end_to_end: bool
    main_ref: str
    main_old: str  # main when the candidate was built: the CAS expected value
    base_commit: str  # B
    tree: str | None  # None when the merge conflicts
    commit: str | None  # None on conflict or when there is nothing to merge
    conflicts: tuple[str, ...]
    #: Queue-time patch-id of main -> candidate, acceptance globs excluded ("" when empty).
    patch_id: str
    diff_sha256: str
    #: ``gitops.content_id`` of the same diff: what verdicts are matched on ("" when empty).
    content_id: str
    #: main changed one of card.spec.context_files between B and main_old.
    touched_context: bool
    context_hits: tuple[str, ...]
    #: main changed a sensitive path (§8.3) between B and main_old.
    touched_sensitive: bool
    sensitive_hits: tuple[str, ...]
    #: The card's own change (main -> candidate, acceptance excluded) touches a sensitive path.
    card_sensitive: bool
    subject: str  # first line of the commit message
    verdict_id: str | None
    attempt_id: str | None
    #: head_sha of the PASS whose main the "moved" paths were measured from (a fresh
    #: judge on an earlier candidate, §9.1 item 3); None: measured from B.
    judged_head: str | None = None
    #: The merged tree is main's own tree: everything, acceptance files included, is
    #: already on main (an EMPTY candidate ``close_in_main`` may close, DN-35).
    in_main: bool = False

    @property
    def ok(self) -> bool:
        return self.tree is not None

    @property
    def empty(self) -> bool:
        """Merged cleanly but adds nothing to main (outside the acceptance files)."""
        return self.tree is not None and self.commit is None


class ReuseCode(StrEnum):
    REUSE = "reuse"  # same patch-id PASS, nothing relevant moved
    FRESH_CHANGED = "fresh_changed"  # no merge-eligible PASS on this patch-id
    FRESH_CONTEXT = "fresh_context"  # main touched the card's context_files
    FRESH_SENSITIVE = "fresh_sensitive"  # large/sensitive card and main touched a sensitive path
    BLOCKED_FAIL = "blocked_fail"  # a FAIL is pinned to this patch-id (§8.5)
    EMPTY = "empty"  # nothing to merge
    CHECKS_ONLY = "checks_only"  # end-to-end card: only §8.1 again (§3.1)


@dataclass(frozen=True, kw_only=True)
class Reuse:
    code: ReuseCode
    verdict_id: str | None  # the PASS that may be reused
    needs_fresh_judge: bool  # judge the candidate SHA before merging
    blocked: bool  # must not merge this patch-id at all
    reason_ko: str
    #: The verdict behind the decision when it is not reused (the FAIL, or the stale PASS).
    prior_verdict_id: str | None = None

    @property
    def may_merge(self) -> bool:
        """True when the candidate may go on to the §8.1 recheck and the CAS merge."""
        return not self.blocked and not self.needs_fresh_judge


class OutcomeKind(StrEnum):
    MERGED = "merged"
    REQUEUED = "requeued"  # main moved: rebuild the candidate
    BUSY = "busy"  # repository lock busy: nothing written, try again later
    # update-ref failed and main did not move (e.g. a stale refs/heads/main.lock): row and
    # card are back to QUEUED like REQUEUED, but the caller counts it as an infra failure
    # so a persistent git fault holds the card instead of looping (§9.1, §5).
    GIT_ERROR = "git_error"


@dataclass(frozen=True, kw_only=True)
class MergeOutcome:
    merge_id: str
    card_id: str
    kind: OutcomeKind
    status: MergeStatus  # merge row status afterwards
    main_sha: str | None  # main afterwards, when read
    reason_ko: str | None = None


class RecoveryKind(StrEnum):
    MERGED = "merged"  # main already holds the candidate
    RETRY = "retry"  # main still at expected_old: queue again, same main
    REBUILD = "rebuild"  # main is elsewhere: queue again, rebuild the candidate
    SKIPPED = "skipped"  # no canonical repo or lock busy: row left COMMITTING


@dataclass(frozen=True, kw_only=True)
class RecoveryAction:
    merge_id: str
    repo_id: str
    card_id: str
    kind: RecoveryKind
    main_sha: str | None
    note_ko: str


@dataclass(frozen=True, kw_only=True)
class E2EGate:
    ready: bool
    waiting_on: tuple[str, ...]  # card ids that must merge first
    reason_ko: str


# ---------------------------------------------------------------------------
# Sensitive paths (§8.3) and small helpers


def sensitive_reason(path: str, *, acceptance_paths: Iterable[str] = ()) -> str | None:
    """Why ``path`` is a §8.3 sensitive path, or None. pyproject.toml is handled by the caller."""
    segs = path.casefold().split("/")
    for word in SENSITIVE_WORDS:
        if any(word in s for s in segs):
            return word
    if segs[-1].startswith(".env"):
        return "env"
    return protected.is_protected(path, acceptance_paths=acceptance_paths)


def _pyproject_changed(canonical: Canonical, ch: Change) -> bool:
    """The protected pyproject.toml tables differ across ``ch`` (§9.3). Strict when unreadable."""
    return _protected_part_changed(canonical, ch, protected.pyproject_protected_change)


def _package_json_changed(canonical: Canonical, ch: Change) -> bool:
    """package.json's jest or babel key differs across ``ch`` (§9.3). Strict when unreadable."""
    return _protected_part_changed(canonical, ch, protected.package_json_protected_change)


def _protected_part_changed(
    canonical: Canonical, ch: Change, differs: Callable[[str | None, str | None], bool]
) -> bool:
    if GITLINK_MODE in (ch.old_mode, ch.new_mode):
        return True
    texts: list[str | None] = []
    for blob in (ch.old_blob, ch.new_blob):
        if blob is None:
            texts.append(None)
            continue
        bt = canonical.blob_text(blob)
        if bt.truncated or bt.binary:
            return True  # cannot prove the protected part is untouched
        texts.append(bt.text)
    return differs(texts[0], texts[1])


def _sensitive_hits(canonical: Canonical, changes: Sequence[Change]) -> tuple[str, ...]:
    """Changed paths that are sensitive. Acceptance files are not counted here.

    P1a-DEFAULT: other cards' acceptance tests reach main with every merge, so they
    would make every large card re-judged; ``acceptance_paths`` is left empty.
    """
    return tuple(
        ch.path
        for ch in changes
        if sensitive_reason(ch.path) is not None
        or (protected.is_pyproject(ch.path) and _pyproject_changed(canonical, ch))
        or (protected.is_package_json(ch.path) and _package_json_changed(canonical, ch))
    )


def _patch_and_sha(
    canonical: Canonical, tree_a: str, tree_b: str, exclude: Sequence[str]
) -> tuple[str, str, str]:
    """(patch-id, sha256 of the diff text, content id) of ``tree_a -> tree_b``. Caller
    holds the lock.

    P1a-DEFAULT: ``git patch-id`` prints nothing for a diff without hunks (a
    mode-only change); such a diff gets ``"diff-sha256:<hex>"`` instead, so it is
    still non-empty and stable. An empty diff gives ("", sha256 of b"", "").
    """
    diff = canonical.diff_text(tree_a, tree_b, exclude)
    digest = hashlib.sha256(diff).hexdigest()
    if not diff:
        return "", digest, ""
    return canonical.patch_id(diff) or f"diff-sha256:{digest}", digest, content_id(diff)


def verdict_patch_id(
    canonical: Canonical,
    *,
    start_tree: str,
    result_tree: str,
    acceptance_globs: Iterable[str] = (),
    lock: bool = True,
    lock_timeout: float = DEFAULT_LOCK_TIMEOUT,
) -> tuple[str, str]:
    """Verdict-time (patch-id, diff sha256) of a build change (§3.1, §9.1 item 3).

    ``diff(start_tree -> result_tree)`` with the acceptance globs excluded. The
    judge records this in the verdict; the queue compares it with the
    candidate's. Pass the same globs as to ``build_candidate``. ``lock=False``
    when the caller already holds ``canonical.lock()`` (it is not re-entrant).
    Worker-thread safe: git only.
    """
    globs = tuple(acceptance_globs)
    if not lock:
        return _patch_and_sha(canonical, start_tree, result_tree, globs)[:2]
    with canonical.lock(timeout=lock_timeout):
        return _patch_and_sha(canonical, start_tree, result_tree, globs)[:2]


def one_line_title(title: str) -> str:
    """The stored card title as one clean line for a commit subject (§16.7 cleaning)."""
    flat = " ".join(clean_text(title).split())
    if len(flat) > TITLE_MAX:
        flat = flat[: TITLE_MAX - 1].rstrip() + "…"
    return flat


def _subject(card: Card) -> str:
    title = one_line_title(card.spec.title)
    return f"orch: {card.id} {title}" if title else f"orch: {card.id}"


def _message(subject: str, card_id: str, verdict_id: str | None, attempt_id: str | None) -> str:
    # P1a-DEFAULT: a missing verdict or attempt is written as "none" so the three
    # trailers are always present.
    return (
        f"{subject}\n\n"
        f"Orch-Card: {card_id}\n"
        f"Orch-Verdict: {verdict_id or 'none'}\n"
        f"Orch-Attempt: {attempt_id or 'none'}\n"
    )


def _check_ids(card: Card, verdict_id: str | None, attempt_id: str | None) -> None:
    # Only manager ids go into the message, never free text (§9.1 item 1).
    if not ids.is_id(card.id, ids.Kind.CARD):
        raise ValueError(f"not a card id: {card.id!r}")
    if verdict_id is not None and not ids.is_id(verdict_id, ids.Kind.VERDICT):
        raise ValueError(f"not a verdict id: {verdict_id!r}")
    if attempt_id is not None and not ids.is_id(attempt_id, ids.Kind.ATTEMPT):
        raise ValueError(f"not an attempt id: {attempt_id!r}")


def _git_date(now: float | None) -> str:
    # "@" makes git read a raw epoch even when it is small (tests inject small clocks).
    return f"@{int(time.time() if now is None else now)} +0000"


def _paths_ko(paths: Sequence[str]) -> str:
    shown = ", ".join(paths[:REASON_PATHS_MAX])
    more = len(paths) - REASON_PATHS_MAX
    return shown + (f" 외 {more}개" if more > 0 else "")


def _selected(entries: Mapping[str, TreeEntry], globs: Sequence[str]) -> dict[str, TreeEntry]:
    return {p: e for p, e in entries.items() if matches_any(p, globs)}


def _within(own: str, globs: Sequence[str]) -> bool:
    """``own`` is one of ``globs``, a literal file path one of them matches, or a glob
    one of them covers: a build card's pin carries helper files and directories of
    its test card's own paths (T10, ``schedule.build_card_pin``)."""
    if own in globs:
        return True
    if "*" not in own and "?" not in own:
        return matches_any(own, globs)
    return any(protected.glob_covers(g, own) for g in globs)


# ---------------------------------------------------------------------------
# Candidate building (worker thread, git only)


def build_candidate(
    canonical: Canonical,
    *,
    card: Card,
    base_commit: str,
    start_tree: str,
    result_tree: str,
    acceptance_globs: Iterable[str] = (),
    own_globs: Iterable[str] | None = None,
    judged_head: str | None = None,
    main_ref: str = MAIN_REF,
    verdict_id: str | None = None,
    attempt_id: str | None = None,
    now: float | None = None,
    lock_timeout: float = DEFAULT_LOCK_TIMEOUT,
) -> Candidate:
    """Build the single candidate commit of a build/chore/plan card on the current main (§9.1 item 1).

    ``acceptance_globs`` are the pin's acceptance paths, AP(T) (required for a
    build card, empty for chore/plan); they are left out of the patch-id as at
    verdict time. ``own_globs`` (default: all of ``acceptance_globs``) are the
    build card's own ``acceptance.paths`` plus what it carries of its test card's
    own paths (``schedule.build_card_pin``): each one of ``acceptance_globs`` or a
    literal file path under them. The theirs side takes the files
    under ``own_globs`` from ``start_tree`` (the pinned ones), so a worker edit
    of them can never ride along even if an earlier check missed it; the rest
    of AP(T) (tests of other build cards sharing the test card) comes from B,
    so those never reach main with this card (§3.1). A merge conflict, or a
    candidate whose own acceptance files differ from the pinned ones after the
    merge, returns ``conflicts`` and no commit. Nothing is written to any ref.

    ``judged_head``: head_sha of the PASS the queue would reuse. When it is a
    candidate judged fresh on a later main (its parent is on main between B
    and now), main's changes are measured from that main, not from B (§9.1
    item 3 "그사이": only changes since that PASS ask for another verdict).
    """
    spec = card.spec
    globs = tuple(acceptance_globs)
    own = globs if own_globs is None else tuple(own_globs)
    if spec.end_to_end:
        raise ValueError("end-to-end cards use build_e2e_candidate (§3.1)")
    if spec.kind is CardKind.TEST:
        raise ValueError("a test card merges with its build card, not alone (§3.1)")
    if spec.kind is CardKind.BUILD and not own:
        raise ValueError("a build card needs its acceptance globs (§3.1)")
    if spec.kind in (CardKind.CHORE, CardKind.PLAN) and globs:
        raise ValueError(f"{spec.kind.value} cards have no acceptance tests (§9.1 item 1)")
    if not all(_within(g, globs) for g in own):
        raise ValueError("own_globs must be among acceptance_globs")
    _check_ids(card, verdict_id, attempt_id)
    with canonical.lock(timeout=lock_timeout):
        main_old = canonical.rev_parse(main_ref)
        base = canonical.rev_parse(f"{base_commit}^{{commit}}")
        start = canonical.tree_of(start_tree)
        result = canonical.tree_of(result_tree)
        # P1a-DEFAULT: the card's acceptance files always come from start_tree (the pinned
        # ones); the rest of AP(T) from B, so another build card's red tests stay off main.
        theirs_tree = result
        if globs and own != globs:
            theirs_tree = canonical.overlay(theirs_tree, canonical.tree_of(base), globs)
        if own:
            theirs_tree = canonical.overlay(theirs_tree, start, own)
        s_commit = canonical.commit_for_tree(start, base)
        w_commit = canonical.commit_for_tree(theirs_tree, s_commit)
        since = _judged_main(canonical, judged_head, base, main_old)
        return _finish(
            canonical,
            card=card,
            main_ref=main_ref,
            main_old=main_old,
            base=base,
            since=since,
            judged_head=judged_head if since != base else None,
            theirs=w_commit,
            exclude=globs,
            pin_globs=own,
            pinned=_selected(canonical.ls_tree(start), own),
            verdict_id=verdict_id,
            attempt_id=attempt_id,
            now=now,
        )


def _judged_main(canonical: Canonical, judged_head: str | None, base: str, main_old: str) -> str:
    """The main commit a reusable PASS saw: its head's parent when that lies on main
    between B and ``main_old`` (a candidate judged fresh, §9.1 item 3), else B.
    Caller holds the lock."""
    if not judged_head or not _OID_RE.fullmatch(judged_head):
        return base
    res = canonical.run(["rev-parse", "--verify", "--quiet", f"{judged_head}^{{commit}}^1"], ok=(0, 1, 128))
    parent = res.stdout.strip().decode("ascii", "replace") if res.returncode == 0 else ""
    if not parent or parent == base:
        return base
    if _is_ancestor(canonical, base, parent) and _is_ancestor(canonical, parent, main_old):
        return parent
    return base


def build_e2e_candidate(
    canonical: Canonical,
    *,
    card: Card,
    base_commit: str,
    acceptance_commit: str | None = None,
    acceptance_globs: Iterable[str] | None = None,
    main_ref: str = MAIN_REF,
    verdict_id: str | None = None,
    attempt_id: str | None = None,
    now: float | None = None,
    lock_timeout: float = DEFAULT_LOCK_TIMEOUT,
) -> Candidate:
    """Candidate for the goal's end-to-end acceptance card, merged alone (§3.1, §9.1 item 1).

    Theirs = ``base_commit`` (the main commit the e2e test attempt started
    from) with the files under ``acceptance_globs`` (default: the card's
    ``acceptance.paths``) taken from the pinned commit (default:
    ``card.acceptance_ref``). Only those files reach main; nothing else of the
    pinned tree does. When ``card.acceptance_hashes`` is set, the taken files
    must match it. The patch-id covers the acceptance files themselves (nothing
    is excluded: they are the change). Call only when ``e2e_gate`` says ready.
    """
    spec = card.spec
    if not spec.end_to_end:
        raise ValueError("not an end-to-end card")
    if acceptance_globs is None:
        acceptance_globs = spec.acceptance.paths if spec.acceptance is not None else ()
    globs = tuple(acceptance_globs)
    if not globs:
        raise ValueError("an end-to-end card needs acceptance globs")
    pin = acceptance_commit or card.acceptance_ref
    if not pin:
        raise ValueError(f"{card.id}: acceptance tests are not pinned yet")
    _check_ids(card, verdict_id, attempt_id)
    with canonical.lock(timeout=lock_timeout):
        main_old = canonical.rev_parse(main_ref)
        base = canonical.rev_parse(f"{base_commit}^{{commit}}")
        pinned_tree = canonical.tree_of(canonical.rev_parse(f"{pin}^{{commit}}"))
        theirs_tree = canonical.overlay(canonical.tree_of(base), pinned_tree, globs)
        if card.acceptance_hashes:
            want = {p: h for p, h in card.acceptance_hashes if matches_any(p, globs)}
            got = canonical.file_hashes(theirs_tree, globs)
            if got != want:
                raise ValueError(f"{card.id}: pinned acceptance files do not match the recorded hashes")
        w_commit = canonical.commit_for_tree(theirs_tree, base)
        return _finish(
            canonical,
            card=card,
            main_ref=main_ref,
            main_old=main_old,
            base=base,
            since=base,
            judged_head=None,
            theirs=w_commit,
            exclude=(),
            pin_globs=globs,
            pinned=_selected(canonical.ls_tree(theirs_tree), globs),
            verdict_id=verdict_id,
            attempt_id=attempt_id,
            now=now,
        )


def _finish(
    canonical: Canonical,
    *,
    card: Card,
    main_ref: str,
    main_old: str,
    base: str,
    since: str,
    judged_head: str | None,
    theirs: str,
    exclude: tuple[str, ...],
    pin_globs: tuple[str, ...],
    pinned: dict[str, TreeEntry],
    verdict_id: str | None,
    attempt_id: str | None,
    now: float | None,
) -> Candidate:
    """Merge theirs onto main and wrap the result. Caller holds the lock.

    ``since`` is where main's own changes are measured from (B, or the main a
    reusable PASS was given on); the merge itself always uses B as its base.
    """
    main_tree = canonical.tree_of(main_old)
    moved = canonical.changes(canonical.tree_of(since), main_tree) if since != main_old else []
    context = card.spec.context_files
    context_hits = tuple(c.path for c in moved if context and matches_any(c.path, context))
    sensitive_hits = _sensitive_hits(canonical, moved)
    subject = _subject(card)
    common = dict(
        card_id=card.id,
        end_to_end=card.spec.end_to_end,
        main_ref=main_ref,
        main_old=main_old,
        base_commit=base,
        touched_context=bool(context_hits),
        context_hits=context_hits,
        touched_sensitive=bool(sensitive_hits),
        sensitive_hits=sensitive_hits,
        subject=subject,
        verdict_id=verdict_id,
        attempt_id=attempt_id,
        judged_head=judged_head,
    )
    merged = canonical.merge_trees(base, main_old, theirs)
    conflicts = merged.conflicts
    if merged.tree is not None and pin_globs:
        # The acceptance files in the candidate must be exactly the pinned ones (§3.1):
        # a main-side edit of them merging in would change what the build is checked against.
        # P1a-DEFAULT: such a difference is reported as a conflict (rework from the new main).
        got = _selected(canonical.ls_tree(merged.tree), pin_globs)
        conflicts = tuple(sorted(p for p in set(got) | set(pinned) if got.get(p) != pinned.get(p)))
    if merged.tree is None or conflicts:
        return Candidate(
            tree=None,
            commit=None,
            conflicts=conflicts,
            patch_id="",
            diff_sha256="",
            content_id="",
            card_sensitive=False,
            **common,
        )
    pid, digest, cid = _patch_and_sha(canonical, main_tree, merged.tree, exclude)
    own = canonical.changes(main_tree, merged.tree, exclude)
    # P1a-DEFAULT: nothing to add outside the acceptance files -> no commit (never acceptance
    # alone on main); reuse_decision reports EMPTY. Otherwise one squash commit whose only
    # parent is main_old, so the CAS is a fast-forward.
    commit = None
    if own:
        message = _message(subject, card.id, verdict_id, attempt_id)
        commit = canonical.commit_tree(merged.tree, [main_old], message, date=_git_date(now))
    return Candidate(
        tree=merged.tree,
        commit=commit,
        conflicts=(),
        patch_id=pid,
        diff_sha256=digest,
        content_id=cid,
        card_sensitive=bool(_sensitive_hits(canonical, own)),
        in_main=merged.tree == main_tree,
        **common,
    )


def with_verdict(
    canonical: Canonical,
    candidate: Candidate,
    *,
    verdict_id: str,
    now: float | None = None,
    lock_timeout: float = DEFAULT_LOCK_TIMEOUT,
) -> Candidate:
    """The same candidate (tree and parent) re-committed with a new ``Orch-Verdict``.

    For a candidate judged fresh (§9.1 item 3): the new PASS id goes into the
    trailer before the CAS merge. Worker-thread safe: git only.
    """
    if candidate.commit is None or candidate.tree is None:
        raise ValueError("candidate has no commit")
    if not ids.is_id(verdict_id, ids.Kind.VERDICT):
        raise ValueError(f"not a verdict id: {verdict_id!r}")
    message = _message(candidate.subject, candidate.card_id, verdict_id, candidate.attempt_id)
    with canonical.lock(timeout=lock_timeout):
        commit = canonical.commit_tree(candidate.tree, [candidate.main_old], message, date=_git_date(now))
    return replace(candidate, commit=commit, verdict_id=verdict_id)


def predict_conflicts(canonical: Canonical, changes: Mapping[str, tuple[str, str]]) -> dict[str, int]:
    """{card id: how many other queued changes touch one of its paths} (§9.1 ordering).

    ``changes`` maps card id -> (start_tree, result_tree). P1a-DEFAULT: the
    prediction is path overlap of the build changes, not a pairwise
    ``merge-tree``; the real ``merge-tree`` runs when the candidate is built.
    Read-only git; worker-thread safe.
    """
    paths = {cid: {c.path for c in canonical.changes(a, b)} for cid, (a, b) in changes.items()}
    return {
        cid: sum(1 for other, theirs in paths.items() if other != cid and mine & theirs)
        for cid, mine in paths.items()
    }


# ---------------------------------------------------------------------------
# Decisions (pure or read-only DB)


def reuse_decision(conn: Connection, *, card: Card, candidate: Candidate, effective_size: Size) -> Reuse:
    """May the candidate reuse an earlier PASS, or must it be judged again (§9.1 item 3, §8.5)?

    Reads the DB only. A FAIL on the candidate's patch-id blocks it (§8.5). A
    PASS on the same patch-id is reused unless main touched the card's
    ``context_files``, or the card is large / sensitive (``effective_size`` is
    the §8.3 recomputed size) and main touched a sensitive path. The
    end-to-end card needs only the §8.1 recheck (§3.1).
    """
    if candidate.card_id != card.id:
        raise ValueError("candidate belongs to another card")
    if not candidate.ok:
        raise ValueError("a conflicting candidate cannot be judged; record_conflict it")
    if candidate.empty:
        return Reuse(
            code=ReuseCode.EMPTY,
            verdict_id=None,
            needs_fresh_judge=False,
            blocked=True,
            reason_ko="main에 이미 같은 내용이 있어 합칠 변경이 없습니다",
        )
    # A FAIL given to any card of the lineage on this change counts (§8.5, §3.1). Matched on
    # the content id, so a git upgrade (patch-id mode) or a moved main does not lose it.
    cid = candidate.content_id or None
    fails = store.lineage_fails_by_patch_id(conn, card.id, candidate.patch_id, content_id=cid)
    if fails:
        return Reuse(
            code=ReuseCode.BLOCKED_FAIL,
            verdict_id=None,
            needs_fresh_judge=False,
            blocked=True,
            reason_ko=f"이 변경은 {fails[-1].id}에서 FAIL 판정을 받아 병합할 수 없습니다",
            prior_verdict_id=fails[-1].id,
        )
    if card.spec.end_to_end:
        # P1a-DEFAULT: the e2e tests were judged when pinned; at merge only §8.1 reruns (§3.1).
        return Reuse(
            code=ReuseCode.CHECKS_ONLY,
            verdict_id=None,
            needs_fresh_judge=False,
            blocked=False,
            reason_ko="종단 수락 테스트는 결정적 검사만 다시 통과하면 됩니다",
        )
    passed = store.find_pass_by_patch_id(conn, card.id, candidate.patch_id, content_id=cid)
    if passed is None:
        return Reuse(
            code=ReuseCode.FRESH_CHANGED,
            verdict_id=None,
            needs_fresh_judge=True,
            blocked=False,
            reason_ko="후보 변경이 판정받은 변경과 달라 다시 판정받습니다",
        )
    if candidate.judged_head is not None and passed.verdict.head_sha != candidate.judged_head:
        # main's changes were measured from the main another PASS was given on; this
        # PASS may have seen an older main, so it cannot vouch for them.
        return Reuse(
            code=ReuseCode.FRESH_CHANGED,
            verdict_id=None,
            needs_fresh_judge=True,
            blocked=False,
            reason_ko="판정받은 main이 달라 후보로 다시 판정받습니다",
            prior_verdict_id=passed.id,
        )
    if candidate.touched_context:
        return Reuse(
            code=ReuseCode.FRESH_CONTEXT,
            verdict_id=None,
            needs_fresh_judge=True,
            blocked=False,
            reason_ko="main이 이 카드의 참고 파일을 바꿔 다시 판정받습니다: "
            + _paths_ko(candidate.context_hits),
            prior_verdict_id=passed.id,
        )
    big = Size(effective_size) is Size.LARGE or candidate.card_sensitive
    if big and candidate.touched_sensitive:
        return Reuse(
            code=ReuseCode.FRESH_SENSITIVE,
            verdict_id=None,
            needs_fresh_judge=True,
            blocked=False,
            reason_ko=f"main이 민감 경로를 바꿔 다시 판정받습니다: {_paths_ko(candidate.sensitive_hits)}",
            prior_verdict_id=passed.id,
        )
    return Reuse(
        code=ReuseCode.REUSE,
        verdict_id=passed.id,
        needs_fresh_judge=False,
        blocked=False,
        reason_ko=f"같은 변경의 PASS 판정({passed.id})을 다시 씁니다",
    )


def _merge_number(merge_id: str) -> int:
    try:
        return ids.parse_id(merge_id, ids.Kind.MERGE)[1]
    except ValueError:
        return 0


def _changes_main(card: Card) -> bool:
    """Build, chore and plan cards: the goal's work the end-to-end card waits for (§3.1).

    Test cards are left out: a build card's tests ride with its build, and the
    end-to-end card is the one waiting.
    """
    return card.spec.kind is not CardKind.TEST


def order_queue(
    queued: Sequence[store.MergeRecord],
    cards_by_id: Mapping[str, Card],
    *,
    predicted_conflicts: Mapping[str, int] | None = None,
) -> list[store.MergeRecord]:
    """The repo's queue in merge order (§9.1): depends_on first, then fewer predicted conflicts, then age.

    ``predicted_conflicts`` is keyed by card id (see ``predict_conflicts``).
    A queued card goes after every queued card it depends on; a queued
    end-to-end card goes after every queued card of its goal that changes main.
    Dependencies outside the queue are not ordered here: ask ``merge_blockers``
    before merging the head. Pure.
    """
    conflicts = predicted_conflicts or {}
    recs = list(queued)
    by_card: dict[str, store.MergeRecord] = {}
    for r in recs:
        by_card.setdefault(r.card_id, r)
    after: dict[str, set[str]] = {r.id: set() for r in recs}
    for r in recs:
        card = cards_by_id.get(r.card_id)
        if card is None:
            continue
        for dep in card.spec.depends_on:
            if dep in by_card and by_card[dep].id != r.id:
                after[r.id].add(by_card[dep].id)
        if card.spec.end_to_end:
            for other in recs:
                oc = cards_by_id.get(other.card_id)
                if other.id != r.id and oc is not None and oc.goal_id == card.goal_id and _changes_main(oc):
                    after[r.id].add(other.id)

    def key(r: store.MergeRecord) -> tuple[int, float, int, str]:
        return (conflicts.get(r.card_id, 0), r.enqueued_at, _merge_number(r.id), r.id)

    by_id = {r.id: r for r in recs}
    waiting = {rid: set(deps) for rid, deps in after.items()}
    heap = [(key(by_id[rid]), rid) for rid, deps in waiting.items() if not deps]
    heapq.heapify(heap)
    out: list[store.MergeRecord] = []
    done: set[str] = set()
    while heap:
        _, rid = heapq.heappop(heap)
        if rid in done:
            continue
        done.add(rid)
        out.append(by_id[rid])
        for other, deps in waiting.items():
            if rid in deps:
                deps.discard(rid)
                if not deps and other not in done:
                    heapq.heappush(heap, (key(by_id[other]), other))
    # A dependency cycle cannot pass intake (§3.2 item 1); keep any leftovers in key order anyway.
    out.extend(sorted((r for r in recs if r.id not in done), key=key))
    return out


def e2e_gate(card: Card, goal_cards: Iterable[Card]) -> E2EGate:
    """May the goal's end-to-end card enter the merge queue now (§3.1, §9.1 item 1)? Pure.

    Ready when its tests are pinned and every other card of the goal that
    changes main (build, chore, plan; P1a-DEFAULT: not only build cards, since
    the end-to-end test covers the goal's combined result) is merged.
    Cancelled cards are ignored; held or running cards keep it waiting.
    """
    if not card.spec.end_to_end:
        raise ValueError("not an end-to-end card")
    waiting = tuple(
        c.id
        for c in goal_cards
        if c.goal_id == card.goal_id
        and c.id != card.id
        and _changes_main(c)
        and c.state not in (CardState.MERGED, CardState.CANCELLED)
    )
    if not card.acceptance_ref or card.state not in (CardState.PINNED, CardState.QUEUED, CardState.MERGING):
        return E2EGate(
            ready=False, waiting_on=waiting, reason_ko="종단 수락 테스트가 아직 고정되지 않았습니다"
        )
    if waiting:
        return E2EGate(
            ready=False,
            waiting_on=waiting,
            reason_ko=f"아직 병합되지 않은 카드가 있어 종단 수락 테스트를 기다립니다: {_paths_ko(waiting)}",
        )
    return E2EGate(
        ready=True,
        waiting_on=(),
        reason_ko="목표의 카드가 모두 병합되어 종단 수락 테스트를 병합할 수 있습니다",
    )


def merge_blockers(card: Card, cards_by_id: Mapping[str, Card]) -> tuple[str, ...]:
    """Card ids that must merge before ``card`` may (§9.1). Empty: free to merge. Pure.

    A dependency must be MERGED, except a non-e2e test card, which counts once
    pinned (its tests ride with the build, §9.1). For the end-to-end card, every
    card of the goal that changes main (see ``e2e_gate``). An unknown id blocks.
    """
    out: list[str] = []
    for dep_id in card.spec.depends_on:
        dep = cards_by_id.get(dep_id)
        if dep is None:
            out.append(dep_id)
            continue
        if dep.state is CardState.MERGED:
            continue
        # P1a-DEFAULT: a pinned test card no longer blocks; its tests ride with the build (§9.1).
        if dep.spec.kind is CardKind.TEST and not dep.spec.end_to_end and dep.state is CardState.PINNED:
            continue
        out.append(dep_id)
    if card.spec.end_to_end:
        out.extend(e2e_gate(card, cards_by_id.values()).waiting_on)
    return tuple(dict.fromkeys(out))


# ---------------------------------------------------------------------------
# DB writes (manager main thread)


def _subjects(repo_id: str, card_id: str, merge_id: str) -> dict[str, str]:
    return {"repo": repo_id, "card": card_id, "merge": merge_id}


def record_conflict(
    conn: Connection,
    *,
    merge_id: str,
    candidate: Candidate,
    now: float | None = None,
    fingerprint: HoldFingerprint | None = None,
) -> str:
    """Record a merge-tree conflict: the card is reworked from the new main, not failed (§9.1).

    In one transaction (nests in a caller's): merge row CONFLICT with the
    reason, card READY for a new attempt (no lineage strike), and a
    ``merge_conflict`` event. P1a-DEFAULT: an end-to-end card is held instead,
    since its tests would have to be re-planned; ``fingerprint`` (the manager's
    ``hold_fingerprint``) goes with that card-problem hold (DN-02). Returns the
    Korean reason.
    """
    if candidate.ok:
        raise ValueError("candidate has no conflict")
    row = store.get_merge(conn, merge_id)
    if row is None:
        raise KeyError(f"merge {merge_id} not found")
    if row.card_id != candidate.card_id:
        raise ValueError("candidate belongs to another card")
    paths = _paths_ko(candidate.conflicts)
    with conn:
        if candidate.end_to_end:
            reason = f"종단 수락 테스트가 main과 겹칩니다. 계획을 고쳐야 합니다: {paths}"
            store.hold_card(
                conn, row.card_id, reason, kind=HoldKind.CARD_PROBLEM, fingerprint=fingerprint, now=now
            )
        else:
            reason = f"main과 겹치는 변경이 있어 새 main에서 다시 작업합니다(실패로 세지 않음): {paths}"
            store.set_card_state(
                conn, row.card_id, CardState.READY, expect=(CardState.MERGING, CardState.QUEUED), now=now
            )
        store.set_merge_status(conn, merge_id, MergeStatus.CONFLICT, reason=reason, now=now)
        events.emit(
            conn,
            events.Kind.MERGE_CONFLICT,
            events.Level.WARN if candidate.end_to_end else events.Level.INFO,
            subject_ids=_subjects(row.repo_id, row.card_id, merge_id),
            payload={"paths": len(candidate.conflicts), "main": candidate.main_old},
            now=now,
        )
    return reason


def _requeue(
    conn: Connection,
    row: store.MergeRecord,
    reason: str,
    *,
    level: events.Level = events.Level.INFO,
    payload: Mapping[str, object] | None = None,
    now: float | None,
) -> None:
    with conn:
        store.set_merge_status(conn, row.id, MergeStatus.QUEUED, reason=reason, now=now)
        store.set_card_state(conn, row.card_id, CardState.QUEUED, expect=CardState.MERGING, now=now)
        events.emit(
            conn,
            events.Kind.CARD_STATE,
            level,
            subject_ids=_subjects(row.repo_id, row.card_id, row.id),
            payload={"state": CardState.QUEUED.value, "reason": reason, **(payload or {})},
            now=now,
        )


def _mark_merged(
    conn: Connection,
    row: store.MergeRecord,
    *,
    commit: str,
    main_old: str | None,
    recovered: bool,
    now: float | None,
    already_in_main: bool = False,
) -> None:
    with conn:
        store.set_merge_status(conn, row.id, MergeStatus.MERGED, now=now)
        store.set_card_state(conn, row.card_id, CardState.MERGED, now=now)
        payload: dict[str, object] = {"commit": commit, "main_old": main_old}
        if recovered:
            payload["recovered"] = True
        if already_in_main:
            payload["already_in_main"] = True
        events.emit(
            conn,
            events.Kind.MERGED,
            events.Level.INFO,
            subject_ids=_subjects(row.repo_id, row.card_id, row.id),
            payload=payload,
            now=now,
        )


def commit_merge(
    conn: Connection,
    canonical: Canonical,
    *,
    merge_id: str,
    candidate: Candidate,
    now: float | None = None,
    lock_timeout: float = COMMIT_LOCK_TIMEOUT,
) -> MergeOutcome:
    """Fast-forward main to the candidate with the §2.1 two-phase record (§9.1 item 4).

    Under ``canonical.lock()``: (1) if main already moved, the row goes back to
    QUEUED without touching git; (2) the row is set COMMITTING with
    ``candidate_sha`` and ``expected_old_sha`` and that transaction commits;
    (3) ``update-ref`` compare-and-swap; (4) MERGED (card MERGED, ``merged``
    event) or, when the CAS lost, back to QUEUED with a Korean reason so the
    candidate is rebuilt. If the CAS raises, main is read back and the row
    settled the same way (back to QUEUED as ``GIT_ERROR`` when main did not
    move, so the caller can count it); if even that fails the row stays
    COMMITTING for ``recover``. Must not run inside ``with conn:`` (step 2 must be on disk
    before step 3). Main thread only; the lock wait is short (BUSY on timeout).
    """
    if conn.in_transaction:
        raise RuntimeError("commit_merge must not run inside a transaction (§2.1 two-phase record)")
    if candidate.commit is None or candidate.tree is None:
        raise ValueError("candidate has no commit to merge")
    row = store.get_merge(conn, merge_id)
    if row is None:
        raise KeyError(f"merge {merge_id} not found")
    if row.card_id != candidate.card_id:
        raise ValueError("candidate belongs to another card")
    if row.status is not MergeStatus.QUEUED:
        raise ValueError(f"merge {merge_id} is {row.status.value}, not queued (run recover first)")
    try:
        with canonical.lock(timeout=lock_timeout):
            return _commit_locked(conn, canonical, row, candidate, now)
    except RepoLockTimeout:
        # Nothing inside takes the lock again, so this can only be the wait above.
        return _outcome(
            row,
            OutcomeKind.BUSY,
            row.status,
            None,
            "저장소가 다른 작업으로 잠겨 있어 잠시 뒤 다시 병합합니다",
        )


def close_in_main(
    conn: Connection,
    canonical: Canonical,
    *,
    merge_id: str,
    candidate: Candidate,
    now: float | None = None,
    lock_timeout: float = COMMIT_LOCK_TIMEOUT,
) -> MergeOutcome:
    """Close a merge whose candidate is main's own tree: no commit, main does not move
    (DN-35, owner 2026-12-07). Under ``canonical.lock()``: when main is still
    ``main_old`` the row and the card become MERGED with a ``merged`` event carrying
    ``already_in_main`` (its ``commit`` is main itself); when main moved the row goes
    back to QUEUED so the candidate is rebuilt. BUSY on a lock timeout. Only for a
    candidate with ``in_main``: an EMPTY one that would land only acceptance files is
    never closed (it is held). Main thread, outside ``with conn:``.
    """
    if conn.in_transaction:
        raise RuntimeError("close_in_main must not run inside a transaction")
    if not (candidate.empty and candidate.in_main):
        raise ValueError("only a candidate whose tree is main's own closes without a commit")
    row = store.get_merge(conn, merge_id)
    if row is None:
        raise KeyError(f"merge {merge_id} not found")
    if row.card_id != candidate.card_id:
        raise ValueError("candidate belongs to another card")
    if row.status is not MergeStatus.QUEUED:
        raise ValueError(f"merge {merge_id} is {row.status.value}, not queued (run recover first)")
    try:
        with canonical.lock(timeout=lock_timeout):
            current = canonical.ref_value(candidate.main_ref)
            if current != candidate.main_old:
                reason = "후보를 만든 뒤 main이 바뀌어 후보를 다시 만듭니다"
                _requeue(conn, row, reason, now=now)
                return _outcome(row, OutcomeKind.REQUEUED, MergeStatus.QUEUED, current, reason)
            _mark_merged(
                conn,
                row,
                commit=candidate.main_old,
                main_old=candidate.main_old,
                recovered=False,
                now=now,
                already_in_main=True,
            )
            _drop_wip(conn, canonical, row.card_id)
            return _outcome(row, OutcomeKind.MERGED, MergeStatus.MERGED, candidate.main_old, None)
    except RepoLockTimeout:
        return _outcome(
            row,
            OutcomeKind.BUSY,
            row.status,
            None,
            "저장소가 다른 작업으로 잠겨 있어 잠시 뒤 다시 병합합니다",
        )


def _commit_locked(
    conn: Connection, canonical: Canonical, row: store.MergeRecord, candidate: Candidate, now: float | None
) -> MergeOutcome:
    assert candidate.commit is not None
    if canonical.rev_parse(f"{candidate.commit}^") != candidate.main_old:
        raise ValueError("candidate is not a single commit on top of main_old")
    current = canonical.ref_value(candidate.main_ref)
    if current != candidate.main_old:
        reason = "후보를 만든 뒤 main이 바뀌어 후보를 다시 만듭니다"
        _requeue(conn, row, reason, now=now)
        return _outcome(row, OutcomeKind.REQUEUED, MergeStatus.QUEUED, current, reason)
    with conn:
        store.set_merge_status(
            conn,
            row.id,
            MergeStatus.COMMITTING,
            candidate_sha=candidate.commit,
            expected_old_sha=candidate.main_old,
            now=now,
        )
    # The COMMITTING record is committed (synchronous=FULL): only now move main.
    try:
        swapped = canonical.update_ref_cas(candidate.main_ref, candidate.commit, candidate.main_old)
    except Exception as e:
        # Settle from what main really is; if main cannot be read either, the row
        # stays COMMITTING and recover() settles it.
        current = canonical.ref_value(candidate.main_ref)
        if current == candidate.commit:
            swapped = True
        elif current == candidate.main_old:
            reason = "병합 중 git 오류로 main을 옮기지 못했습니다" + _git_detail(e)
            _requeue(conn, row, reason, level=events.Level.WARN, now=now)
            return _outcome(row, OutcomeKind.GIT_ERROR, MergeStatus.QUEUED, current, reason)
        else:
            raise
    if swapped:
        _mark_merged(
            conn, row, commit=candidate.commit, main_old=candidate.main_old, recovered=False, now=now
        )
        _drop_wip(conn, canonical, row.card_id)
        return _outcome(row, OutcomeKind.MERGED, MergeStatus.MERGED, candidate.commit, None)
    current = canonical.ref_value(candidate.main_ref)
    reason = "병합 직전에 main이 바뀌어 후보를 다시 만듭니다"
    _requeue(conn, row, reason, now=now)
    return _outcome(row, OutcomeKind.REQUEUED, MergeStatus.QUEUED, current, reason)


def _git_detail(err: BaseException) -> str:
    """git's first stderr line, for the person (e.g. which ref lock is stuck), short.

    A long line keeps its end, where git names the file (``.../main.lock': File exists.``).
    """
    tail = err.stderr_tail if isinstance(err, GitError) else ""
    line = next((ln.strip() for ln in tail.splitlines() if ln.strip()), "")
    if len(line) > 160:
        line = "…" + line[-159:]
    return f" ({line})" if line else ""


def _drop_wip(conn: Connection, canonical: Canonical, card_id: str) -> None:
    """Best effort, lock held: the merged card's snapshot refs are no longer read (§17.3)."""
    try:
        canonical.drop_wip_refs(a.id for a in store.list_attempts_for_card(conn, card_id))
    except (GitError, ValueError):
        pass  # left for the disk-floor cleanup


def _outcome(
    row: store.MergeRecord, kind: OutcomeKind, status: MergeStatus, main_sha: str | None, reason: str | None
) -> MergeOutcome:
    return MergeOutcome(
        merge_id=row.id, card_id=row.card_id, kind=kind, status=status, main_sha=main_sha, reason_ko=reason
    )


def _is_ancestor(canonical: Canonical, older: str, newer: str) -> bool:
    res = canonical.run(["merge-base", "--is-ancestor", older, newer], ok=(0, 1, 128))
    return res.returncode == 0


def recover(
    conn: Connection,
    canonicals: Mapping[str, Canonical],
    *,
    now: float | None = None,
    lock_timeout: float = COMMIT_LOCK_TIMEOUT,
) -> list[RecoveryAction]:
    """Settle every merge row left COMMITTING by a crash (§2.1). Idempotent.

    Per row, under that repo's lock: main == candidate (or main already
    contains it) -> MERGED; main == expected_old -> QUEUED to retry; anything
    else -> QUEUED to rebuild, with a note. Run at manager start before the
    queue moves, and whenever ``get_committing`` is not empty. Main thread.
    """
    actions: list[RecoveryAction] = []
    for row in store.get_committing(conn):
        canonical = canonicals.get(row.repo_id)
        if canonical is None:
            actions.append(
                _action(row, RecoveryKind.SKIPPED, None, "정본 저장소를 찾지 못해 병합 기록을 그대로 둡니다")
            )
            continue
        repo = store.get_repo(conn, row.repo_id)
        main_ref = f"refs/heads/{repo.default_branch}" if repo is not None else MAIN_REF
        try:
            with canonical.lock(timeout=lock_timeout):
                actions.append(_settle(conn, canonical, row, main_ref, now))
        except RepoLockTimeout:
            actions.append(
                _action(row, RecoveryKind.SKIPPED, None, "저장소가 잠겨 있어 다음에 다시 확인합니다")
            )
    return actions


def _settle(
    conn: Connection, canonical: Canonical, row: store.MergeRecord, main_ref: str, now: float | None
) -> RecoveryAction:
    main = canonical.ref_value(main_ref)
    cand, old = row.candidate_sha, row.expected_old_sha
    if main is not None and cand and (main == cand or _is_ancestor(canonical, cand, main)):
        note = "병합 도중 멈췄지만 main에 이미 반영되어 병합 완료로 기록했습니다"
        if main != cand:
            note += " (main이 그 뒤로 더 나아가 있습니다)"
        _mark_merged(conn, row, commit=cand, main_old=old, recovered=True, now=now)
        _drop_wip(conn, canonical, row.card_id)
        return _action(row, RecoveryKind.MERGED, main, note)
    if main is not None and main == old:
        note = "병합 도중 관리 프로그램이 멈췄습니다. 같은 main에서 다시 시도합니다"
        _requeue(conn, row, note, level=events.Level.WARN, payload={"recovered": True}, now=now)
        return _action(row, RecoveryKind.RETRY, main, note)
    note = "병합 도중 관리 프로그램이 멈췄고 main이 예상과 달라 후보를 다시 만듭니다"
    if main is None:
        note += " (main 브랜치를 읽지 못했습니다)"
    _requeue(conn, row, note, level=events.Level.WARN, payload={"recovered": True}, now=now)
    return _action(row, RecoveryKind.REBUILD, main, note)


def _action(row: store.MergeRecord, kind: RecoveryKind, main: str | None, note: str) -> RecoveryAction:
    return RecoveryAction(
        merge_id=row.id, repo_id=row.repo_id, card_id=row.card_id, kind=kind, main_sha=main, note_ko=note
    )
