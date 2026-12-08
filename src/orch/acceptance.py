"""Acceptance-test pins (DESIGN §3.1, §3.2 item 6, §8.1 item 3, §9.1 item 1).

A ``kind=test`` card that passed its red check and its verdict is not merged
into ``main`` (its tests are red there). Its tests are pinned instead:

- ``pin``: the base tree with only the acceptance-path files taken from the
  test card's collected result tree becomes a commit on top of the base
  commit, and ``refs/orch/acceptance/<card_id>`` is created for it. The ref is
  created once and never moved (compare-and-swap from "absent"); the sha256 of
  every pinned file is returned for the DB (``Card.acceptance_hashes``).
- ``build_start_tree``: the tree a build worker starts from, the base tree
  with the pinned acceptance files laid over it (§3.1). The manager measures
  the build diff against this tree, so the acceptance files never show up as
  build changes.
- ``verify_hashes``: the pinned files are byte-for-byte what was pinned (§8.1
  item 3), and, given the acceptance globs, nothing else sits under them.
- ``missing_package_modules``: the pre-filter of a build card's pinned Python
  acceptance files before its paid run (DN-18): a module they import that no
  build of that card can make.
- ``preview_pin``: the pin ``pin`` would make, without the ref, for the build
  preview at the test card's red check (DN-18, ``pipeline.build_preview``).

Git writes (objects, the ref) happen under ``canonical.lock()``. That lock is
not re-entrant: a caller that already holds it passes ``lock_held=True``.
Nothing here opens the DB; the manager stores what these functions return.
"""

from __future__ import annotations

import ast
import contextlib
from collections.abc import Collection, Iterable, Mapping, Sequence
from dataclasses import dataclass

from orch import ids
from orch import protected as prot
from orch.gitops import EXEC_MODE, FILE_MODE, GITLINK_MODE, Canonical, matches_any

ACCEPTANCE_REF_PREFIX = "refs/orch/acceptance/"

#: Modes a pinned acceptance file may have. P1a-DEFAULT: acceptance files are
#: regular files; a symlink or gitlink under an acceptance path is refused.
REGULAR_MODES = frozenset({FILE_MODE, EXEC_MODE})


class PinError(Exception):
    """A pin cannot be made or does not match its record. ``str(e)`` is Korean."""


class PinExists(PinError):
    """``refs/orch/acceptance/<card_id>`` already points somewhere else."""


@dataclass(frozen=True, kw_only=True)
class Pin:
    """One pinned acceptance-test set (§3.1)."""

    card_id: str  # the kind=test card
    ref: str  # refs/orch/acceptance/<card_id>
    commit: str  # parent: the base commit the test card started from
    tree: str
    #: Acceptance globs the pin covers: AP(T), every acceptance path of the test card.
    paths: tuple[str, ...]
    #: sha256 of every pinned file, by path (§3.1 "파일 해시를 DB에 기록").
    file_hashes: Mapping[str, str]

    @property
    def hashes_record(self) -> tuple[tuple[str, str], ...]:
        """The shape of ``model.Card.acceptance_hashes``: sorted (path, sha256) pairs."""
        return tuple(sorted(self.file_hashes.items()))


def pin_ref(card_id: str) -> str:
    """``refs/orch/acceptance/<card_id>``; ``card_id`` must be a card id like ``C00001``."""
    ids.parse_id(card_id, ids.Kind.CARD)
    return ACCEPTANCE_REF_PREFIX + card_id


def _locked(canonical: Canonical, held: bool) -> contextlib.AbstractContextManager[None]:
    return contextlib.nullcontext() if held else canonical.lock()


def _paths(acceptance_paths: Iterable[str]) -> tuple[str, ...]:
    paths = tuple(acceptance_paths)
    if not paths:
        raise ValueError("acceptance_paths is empty")
    return paths


def pin(
    canonical: Canonical,
    *,
    card_id: str,
    base_commit: str,
    test_result_tree: str,
    acceptance_paths: Sequence[str],
    lock_held: bool = False,
) -> Pin:
    """Pin a test card's acceptance files (§3.1, after the red check of §3.2 item 6).

    The pinned tree is the base tree with every path matching
    ``acceptance_paths`` taken from ``test_result_tree`` (matching base files
    the result no longer has are dropped); nothing outside the acceptance
    paths is taken from the worker. The commit wraps that tree on top of
    ``base_commit`` (deterministic, so a retry after a crash makes the same
    commit). The ref is created with compare-and-swap from "absent": if it
    already holds this very commit the call is a no-op, any other value
    raises ``PinExists`` (pins are immutable).

    Raises ``PinError`` when no acceptance file would be pinned or one of them
    is not a regular file.
    """
    ref = pin_ref(card_id)
    paths = _paths(acceptance_paths)
    with _locked(canonical, lock_held):
        commit, tree = _pin_commit(canonical, base_commit, test_result_tree, paths)
        if not canonical.update_ref_cas(ref, commit, None):
            current = canonical.ref_value(ref)
            if current != commit:
                raise PinExists(f"{card_id}의 수락 테스트는 이미 다른 내용으로 고정되어 있습니다")
        hashes = canonical.file_hashes(tree, paths)
    return Pin(card_id=card_id, ref=ref, commit=commit, tree=tree, paths=paths, file_hashes=hashes)


def preview_pin(
    canonical: Canonical,
    *,
    card_id: str,
    base_commit: str,
    test_result_tree: str,
    acceptance_paths: Sequence[str],
    lock_held: bool = False,
) -> Pin:
    """The pin ``pin`` would make from these inputs, without its ref (DN-18): the build
    preview at the red check runs each build card's criteria on the start tree this pin
    gives (``build_start_tree``). Same commit and tree as the later ``pin`` (deterministic);
    the commit object stays unreferenced. Raises ``PinError`` as ``pin`` does."""
    ref = pin_ref(card_id)
    paths = _paths(acceptance_paths)
    with _locked(canonical, lock_held):
        commit, tree = _pin_commit(canonical, base_commit, test_result_tree, paths)
        hashes = canonical.file_hashes(tree, paths)
    return Pin(card_id=card_id, ref=ref, commit=commit, tree=tree, paths=paths, file_hashes=hashes)


def _pin_commit(
    canonical: Canonical, base_commit: str, test_result_tree: str, paths: tuple[str, ...]
) -> tuple[str, str]:
    """(commit, tree) of a pin; the caller holds the repository lock."""
    base = canonical.rev_parse(f"{base_commit}^{{commit}}")
    tree = canonical.overlay(canonical.tree_of(base), test_result_tree, paths)
    entries = {p: e for p, e in canonical.ls_tree(tree).items() if matches_any(p, paths)}
    if not entries:
        raise PinError("고정할 수락 테스트 파일이 없습니다")
    odd = sorted(p for p, e in entries.items() if e.mode not in REGULAR_MODES)
    if odd:
        raise PinError(f"수락 테스트 경로에 일반 파일이 아닌 항목이 있습니다: {odd[0]}")
    return canonical.commit_for_tree(tree, base), tree


def load_pin(
    canonical: Canonical,
    *,
    card_id: str,
    acceptance_paths: Sequence[str],
    file_hashes: Mapping[str, str],
) -> Pin | None:
    """Rebuild a ``Pin`` from the ref and the hashes the DB recorded; None if not pinned.

    Raises ``PinError`` when the pinned files no longer match the record (the
    ref moved or objects were replaced: an integrity problem, §7.1).
    """
    ref = pin_ref(card_id)
    paths = _paths(acceptance_paths)
    commit = canonical.ref_value(ref)
    if commit is None:
        return None
    tree = canonical.tree_of(commit)
    problems = verify_hashes(canonical, tree, file_hashes, acceptance_paths=paths)
    if problems:
        raise PinError(f"{card_id}의 고정된 수락 테스트가 기록과 다릅니다: {problems[0]}")
    return Pin(card_id=card_id, ref=ref, commit=commit, tree=tree, paths=paths, file_hashes=dict(file_hashes))


def narrow(pin: Pin, acceptance_paths: Sequence[str]) -> Pin:
    """The part of ``pin`` under ``acceptance_paths`` (a build card's own paths within AP(T)).

    Several build cards may share one test card (§3.1): each merges only its own
    acceptance tests, so the merge candidate and its recheck use this narrowed pin.
    """
    paths = _paths(acceptance_paths)
    hashes = {p: h for p, h in pin.file_hashes.items() if matches_any(p, paths)}
    return Pin(
        card_id=pin.card_id, ref=pin.ref, commit=pin.commit, tree=pin.tree, paths=paths, file_hashes=hashes
    )


def build_start_tree(
    canonical: Canonical, *, base_commit: str, pins: Sequence[Pin], lock_held: bool = False
) -> str:
    """Base tree + the pinned acceptance files of each pin, only under its paths (§3.1).

    Used as the build attempt's start tree, and by the merge queue as the
    tree the candidate's build change is measured against (§9.1 item 1).
    The result is checked against every pin's hashes; a mismatch raises
    ``PinError`` (overlapping pins, or a corrupted pin).
    """
    with _locked(canonical, lock_held):
        tree = canonical.tree_of(canonical.rev_parse(f"{base_commit}^{{commit}}"))
        for p in pins:
            tree = canonical.overlay(tree, p.commit, p.paths)
    for p in pins:
        problems = verify_hashes(canonical, tree, p.file_hashes, acceptance_paths=p.paths)
        if problems:
            raise PinError(f"{p.card_id}의 수락 테스트를 시작 트리에 올리지 못했습니다: {problems[0]}")
    return tree


def verify_hashes(
    canonical: Canonical,
    tree: str,
    expected: Mapping[str, str],
    *,
    acceptance_paths: Sequence[str] | None = None,
) -> list[str]:
    """Problems (Korean, one per path) when ``tree`` does not carry the pinned files.

    Every expected path must be a regular file whose sha256 is the recorded
    one (§8.1 item 3). With ``acceptance_paths``, any other file (or gitlink)
    under those globs is a problem too: an added test file could change what
    the acceptance run collects. Empty list: the pinned files are intact.
    """
    entries = canonical.ls_tree(tree)
    globs = tuple(acceptance_paths) if acceptance_paths is not None else tuple(expected)
    actual = canonical.file_hashes(tree, globs) if globs else {}
    problems: list[str] = []
    for path in sorted(expected):
        entry = entries.get(path)
        if entry is None:
            problems.append(f"수락 테스트 파일이 없습니다: {path}")
        elif entry.mode not in REGULAR_MODES:
            problems.append(f"수락 테스트 파일이 일반 파일이 아닙니다: {path}")
        elif actual.get(path) != expected[path]:
            problems.append(f"수락 테스트 파일이 고정본과 다릅니다: {path}")
    if acceptance_paths is not None:
        extra = {p for p in actual if p not in expected}
        extra |= {
            p
            for p, e in entries.items()
            if e.mode == GITLINK_MODE and matches_any(p, globs) and p not in expected
        }
        problems += [f"고정되지 않은 파일이 수락 테스트 경로에 있습니다: {p}" for p in sorted(extra)]
    return problems


#: DN-18: package roots a first-party import resolves from (the repo root, ``src/``).
IMPORT_ROOTS = ("", "src/")
#: Exceptions whose ``except`` makes the imports of its ``try`` optional.
_OPTIONAL_IMPORT = frozenset({"ImportError", "ModuleNotFoundError", "Exception", "BaseException"})


def _optional_try(node: ast.Try) -> bool:
    for h in node.handlers:
        names = h.type.elts if isinstance(h.type, ast.Tuple) else [h.type]
        for n in names:
            if n is None or (isinstance(n, ast.Name) and n.id in _OPTIONAL_IMPORT):
                return True
            if isinstance(n, ast.Attribute) and n.attr in _OPTIONAL_IMPORT:
                return True
    return False


def _type_checking(test: ast.expr) -> bool:
    return (isinstance(test, ast.Name) and test.id == "TYPE_CHECKING") or (
        isinstance(test, ast.Attribute) and test.attr == "TYPE_CHECKING"
    )


def _imported_modules(tree: ast.AST) -> list[str]:
    """Absolute module names imported anywhere (functions too), minus optional ones:
    under ``try`` with an ImportError handler, or under ``if TYPE_CHECKING``."""
    out: list[str] = []

    def walk(node: ast.AST) -> None:
        if isinstance(node, ast.Import):
            out.extend(a.name for a in node.names)
            return
        if isinstance(node, ast.ImportFrom):
            if not node.level and node.module:
                out.append(node.module)
            return
        if isinstance(node, ast.Try | ast.TryStar) and _optional_try(node):
            for child in (*node.handlers, *node.orelse, *node.finalbody):
                walk(child)
            return
        if isinstance(node, ast.If) and _type_checking(node.test):
            for child in node.orelse:
                walk(child)
            return
        for child in ast.iter_child_nodes(node):
            walk(child)

    walk(tree)
    return out


def module_bases(module: str, roots: Iterable[str] = IMPORT_ROOTS) -> list[str]:
    """Where a dotted module may live under each root, without a suffix: ``<root>a/b`` is
    ``a/b.py``, the package ``a/b/__init__.py`` or a namespace directory ``a/b/``. Empty
    for a name that is not dotted identifiers."""
    parts = module.split(".")
    if not all(p.isidentifier() for p in parts):
        return []
    rel = "/".join(parts)
    return [f"{r}{rel}" for r in dict.fromkeys(roots)]


def module_makeable(module: str, provided: Sequence[str], roots: Iterable[str] = IMPORT_ROOTS) -> bool:
    """A card whose owns globs (and its dependencies') are ``provided`` may make ``module``:
    its file or package under a root (``IMPORT_ROOTS`` by default) overlaps one of the
    globs (DN-18)."""
    return any(
        prot.globs_may_overlap(g, t)
        for base in module_bases(module, roots)
        for g in provided
        for t in (f"{base}.py", f"{base}/**")
    )


def missing_package_modules(
    sources: Mapping[str, str], tree_paths: Collection[str], provided: Sequence[str]
) -> list[tuple[str, str]]:
    """(file, module) for each module a Python acceptance file imports (inside functions
    too) that is a submodule of a package the start tree has, is not in that tree and is
    not under ``provided`` (owns globs of the build card and the cards it waits for): no
    build of the card can make it, so its criteria cannot pass (DN-18).

    Left alone: a top-level name the tree has no package for (third party, or a module
    a card adds), relative imports, and optional imports (``_imported_modules``). The
    checks after the build stay the backstop. A file that does not parse is skipped."""
    if not sources:
        return []
    dirs = {p[: i + 1] for p in tree_paths for i, ch in enumerate(p) if ch == "/"}

    def exists(base: str) -> bool:
        return f"{base}.py" in tree_paths or f"{base}/__init__.py" in tree_paths or f"{base}/" in dirs

    def made(base: str) -> bool:
        return any(prot.globs_may_overlap(g, t) for g in provided for t in (f"{base}.py", f"{base}/**"))

    out: list[tuple[str, str]] = []
    for path in sorted(sources):
        try:
            tree = ast.parse(sources[path], filename=path)
        except (SyntaxError, ValueError):
            continue
        for module in dict.fromkeys(_imported_modules(tree)):
            parts = module.split(".")
            roots = [r for r in IMPORT_ROOTS if f"{r}{parts[0]}/" in dirs]
            if not roots or len(parts) < 2:
                continue
            for i in range(2, len(parts) + 1):
                bases = [r + "/".join(parts[:i]) for r in roots]
                if any(exists(b) for b in bases):
                    continue
                if not any(made(b) for b in bases):
                    out.append((path, ".".join(parts[:i])))
                break
    return out
