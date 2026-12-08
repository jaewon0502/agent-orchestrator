"""Deterministic checks of one candidate tree (DESIGN §8.1, §3.2 item 6, §5 flaky tests).

The order of §8.1 (v4): nothing the worker wrote runs before the
non-executing checks pass.

1. ``nonexec_stage`` (§8.1 items 1-2): the manager's own diff of two trees
   (never the worker's .git, §7.1), turned into ``nonexec.PathChange`` records
   for the path / symlink / protected-file rules, then ``static.scan`` on the
   added lines of the changed text files.
2. ``red_check_stage`` (§3.2 item 6, test cards before the pin): the base
   tree plus only the test card's files, run in R2; every acceptance test
   must be collected and fail. For the end-to-end card the base is the
   attempt base with the goal's build work undone when the attempt started
   after a build merged (``red_base_tree``, P1a-DEFAULT). Once it passed,
   ``build_preview`` (DN-18) runs each build card's criteria on the start
   tree the pin would give it: placement problems fail the red check, the
   build card's own problems hold it at the pin (the manager decides,
   ``preview_findings`` reads the runs).
3. Acceptance criteria (§8.1 item 3): the candidate with the pinned
   acceptance originals and the base's protected test-config files laid over
   it (``acceptance_check_tree``), pinned hashes verified, then the card's
   ``done_criteria`` in R2 (``run_criteria``). A build card may not add test
   files (nonexec ``test_added``), so no test code it wrote runs in a check or
   reaches main; ``without_new_test_files`` stays as a backstop.
4. ``full_test_stage`` (§8.1 item 4): the repo's full test command on the
   base tree (cached per base tree) and on the candidate; base-passing tests
   must still pass, skip/xfail/deselect must not grow; failures are re-run
   for the flaky rule of §5.
5. Coverage (§8.1 item 5) is not part of P1a; it is reported as skipped.

``run_checks`` chains them and stops at the first failing stage.

Threading (wave-2 contract): every function here runs in a worker thread,
takes everything injected (canonical repo, R2 backend, cache), never opens
the DB and never writes it. Git object writes (overlay trees) happen under
``canonical.lock()``; a caller that already holds that lock passes
``lock_held=True`` (the lock is not re-entrant). R2 runs never hold the lock.

Result classes (§5): a failing stage is a task failure (``task_fail``); an
R2 backend failure or an R2 timeout is not (``infra_error`` / ``timed_out``,
mapped to ``transient`` / ``timeout_infra`` by ``CheckReport.outcome``).
"""

from __future__ import annotations

import configparser
import contextlib
import fnmatch
import io
import os
import re
import shlex
import shutil
import sys
import tarfile
import tempfile
import time
import tomllib
import unicodedata
from collections.abc import Iterable, Iterator, Mapping, MutableMapping, Sequence
from dataclasses import dataclass, field, replace
from enum import StrEnum
from pathlib import Path
from typing import Literal

from orch import acceptance, redact
from orch import protected as prot
from orch.checks import CheckFailure, is_test_file, language, nonexec, runs_as_test, static
from orch.checks import criteria as crit
from orch.checks.junit import (
    GOTESTSUM,
    JEST,
    NEXTEST,
    PYTEST,
    VITEST,
    CaseStatus,
    JUnitError,
    JUnitReport,
    import_error,
    parse_junit,
    pytest_deselected,
    pytest_output_problem,
)
from orch.gitops import (
    EXEC_MODE,
    FILE_MODE,
    GITLINK_MODE,
    SLOW_TIMEOUT,
    SYMLINK_MODE,
    Canonical,
    Change,
    NumStat,
    TreeEntry,
)
from orch.gitops import matches_any as path_in
from orch.model import Card, CardKind, CardSpec, DoneCriterion
from orch.runners.base import R2Backend, R2Job, R2Result
from orch.runners.docker import MAX_TREE_BYTES
from orch.types import Outcome

# ---------------------------------------------------------------------------
# Limits (P1a-DEFAULT values)

#: Bytes read from a changed blob to tell text from binary (git's own rule: a NUL in the first 8000).
SNIFF_BYTES = 8000
#: Characters of added lines scanned per file. A code file with more fails the static stage
#: (strict side: a tripwire could hide past the cap); other files are scanned up to the cap.
#: Python files are read whole for the ast pass, so a larger Python file fails too.
MAX_SCAN_CHARS = 4 * 1024 * 1024
#: Largest pyproject.toml read for the protected-table comparison.
MAX_PYPROJECT_BYTES = 1024 * 1024
#: Largest symlink target read.
MAX_LINK_BYTES = 4096
#: Re-runs of the full test command when a base-passing test fails on the candidate (§5):
#: two more on the candidate, three more on the base.
CAND_RERUNS = 2
BASE_RERUNS = 3
#: Size caps of what the reports carry.
_MAX_TEST_OUTPUT = 20
_MESSAGE_CHARS = 300
_SUMMARY_LINE_CHARS = 300
_SUMMARY_FAILURES = 20

COVERAGE_NOTE_KO = "커버리지 검사(§8.1 5번)는 P1a에서 하지 않습니다"
NO_FULL_TEST_NOTE_KO = "전체 테스트 명령이 정해지지 않아 §8.1 4번을 건너뛰었습니다"
NO_CRITERIA_NOTE_KO = "done_criteria가 없어 §8.1 3번을 건너뛰었습니다"
UNRUN_NEW_TESTS_KO = "카드가 새로 추가한 테스트 파일은 §8.1 3·4번 실행에서 뺐습니다"
#: P1a-DEFAULT (§3.2 item 6, 2026-12-08): the end-to-end card's red check ran on its attempt
#: base with the goal's build work undone (``run_checks`` ``red_base_tree``), not on the
#: attempt base itself, which already holds that build. Told to the judge and to the next worker.
E2E_RED_BASE_NOTE_KO = (
    "종단 수락 카드라 red 확인은 작업을 시작한 main에서 이 목표 build 카드들의 owns_paths만 "
    "병합 전으로 되돌린 트리에서 했습니다. 작업을 시작한 main에는 build가 병합되어 있어 "
    "테스트가 통과할 수 있습니다"
)
#: DN-25: head of the judge summary line naming the rules code already proved on this change.
PROVED_KO = "관리 프로그램이 증명함"
#: DN-25: a plan card's changes to protected, hijack or test-config files are not proved.
PLAN_SENSITIVE_KO = "plan 카드가 바꾼 보호·임포트·테스트 설정 파일 (증명하지 않음, 직접 검토)"
CRITERION_TEST_PATH_KO = (
    "카드의 done_criteria가 build 카드가 만들 수 없는 테스트 경로를 가리킵니다. 카드를 고쳐야 합니다"
)
#: P1a-DEFAULT (review round 3, T14): a build card cannot add tests (§8.1 items 1-2), so a
#: tests_min above what its pinned and base tests hold can never pass. Held at once, no strike.
CRITERION_TESTS_MIN_KO = (
    "카드 문제: 기준이 실행하는 테스트 수가 tests_min보다 적습니다. "
    "build 카드는 테스트를 더할 수 없어 카드를 고쳐야 합니다"
)
#: P1a-DEFAULT (review round 4, U0/U1/U7): a pinned acceptance file the card brings to main
#: fails in the full test after the card's own criteria passed (§14: no failing acceptance
#: test on main). The worker cannot change pinned files, so another attempt fails the same
#: way: held at once with this text, no strike (``_pinned_failures``).
PINNED_TEST_RED_KO = (
    "카드 문제: 이 카드와 함께 main에 올라갈 고정된 수락 테스트가 전체 테스트에서 통과하지 못합니다. "
    "작업자는 고정된 테스트를 고칠 수 없어 다시 해도 같습니다. 카드의 done_criteria가 돌리지 않는 "
    "테스트이거나, 다른 build 카드의 코드가 필요한 테스트이거나, test 카드가 지우거나 이름을 바꾼 "
    "기존 테스트입니다. 카드를 고쳐야 합니다"
)
#: ``CheckReport.infra_error`` texts that blame the card, not the work or the check place:
#: the manager holds the card at once (no strike, no retry). ``CheckReport.card_problem``.
CARD_PROBLEM_PREFIXES = (CRITERION_TEST_PATH_KO, CRITERION_TESTS_MIN_KO, PINNED_TEST_RED_KO)

Phase = Literal["attempt", "merge"]


class Stage(StrEnum):
    NONEXEC = "nonexec"  # §8.1 items 1-2
    RED_CHECK = "red_check"  # §3.2 item 6
    ACCEPTANCE = "acceptance"  # §8.1 item 3
    FULL_TEST = "full_test"  # §8.1 item 4
    COVERAGE = "coverage"  # §8.1 item 5, not in P1a
    DONE = "done"


STAGE_KO: dict[Stage, str] = {
    Stage.NONEXEC: "비실행 검사",
    Stage.RED_CHECK: "red 확인",
    Stage.ACCEPTANCE: "수락 기준",
    Stage.FULL_TEST: "전체 테스트",
    Stage.COVERAGE: "커버리지",
    Stage.DONE: "완료",
}


class TreeTarError(Exception):
    """The tree cannot be packed for R2. ``str(e)`` is Korean. Reported as an infra error."""


def _spec(card: Card | CardSpec) -> CardSpec:
    return card.spec if isinstance(card, Card) else card


def _locked(canonical: Canonical, held: bool) -> contextlib.AbstractContextManager[None]:
    return contextlib.nullcontext() if held else canonical.lock()


# ---------------------------------------------------------------------------
# §8.1 items 1-2: non-executing checks


@dataclass(frozen=True, kw_only=True)
class NonExecResult:
    ok: bool
    failures: tuple[CheckFailure, ...]
    changes: tuple[nonexec.PathChange, ...]
    #: Added lines per changed text file (what static.scan read).
    changed_lines: Mapping[str, tuple[str, ...]]
    numstat: tuple[NumStat, ...]

    @property
    def added_lines(self) -> int:
        return sum(n.added or 0 for n in self.numstat)

    @property
    def deleted_lines(self) -> int:
        return sum(n.deleted or 0 for n in self.numstat)

    @property
    def binary_files(self) -> int:
        return sum(1 for n in self.numstat if n.added is None)


def nonexec_stage(
    canonical: Canonical,
    *,
    card: Card | CardSpec,
    from_tree: str,
    to_tree: str,
    acceptance_paths: Sequence[str],
    build_diff: bool = True,
    base_symlinks: Mapping[str, str] | None = None,
    test_ids: Sequence[str] = (),
    collect: PytestCollect | None = None,
    shadow_names: Sequence[str] | None = None,
) -> NonExecResult:
    """§8.1 items 1-2 on the change ``from_tree`` -> ``to_tree``. Runs no repository code.

    ``from_tree`` is the attempt's start tree (base + acceptance overlay) and
    ``to_tree`` the collected result tree: the build diff is measured against
    the start tree (§3.1), so a change under an acceptance path is the
    worker's. For the merge candidate the caller passes main + the pin
    overlay as ``from_tree`` (``acceptance.build_start_tree``), which keeps the
    same meaning. ``acceptance_paths`` and ``test_ids`` are every acceptance
    glob and test id of the goal (other cards' included).

    Renames arrive as delete + add (``--no-renames``); symlink targets are read
    from their blobs; gitlinks keep mode 160000 (refused by the nonexec rule).
    A changed pyproject.toml or package.json is passed as (old, new) text; when
    either side cannot be read faithfully it is left out, so nonexec fails it (strict).
    ``collect``: what pytest collects as tests besides ``checks.is_test_file``
    (default ``pytest_collect`` of ``from_tree`` with the card's criteria; the
    card cannot change that test config). A doctest text file counts when
    either side holds an example. ``shadow_names``: import-shadow names measured on
    the R2 image (``R2Plan.shadow_names``, DN-32).
    """
    spec = _spec(card)
    acc = tuple(acceptance_paths)
    if collect is None:
        collect = pytest_collect(canonical, from_tree, criteria=spec.done_criteria)
    raw = canonical.changes(from_tree, to_tree)
    changes: list[nonexec.PathChange] = []
    pyproject_texts: dict[str, tuple[str | None, str | None]] = {}
    doctest_files = {
        c.path
        for c in raw
        if prot.matches_any(c.path, collect.doctest_globs, casefold=True)
        and any(
            mode in (FILE_MODE, EXEC_MODE) and doctest_text_is_test(canonical, blob)
            for blob, mode in ((c.old_blob, c.old_mode), (c.new_blob, c.new_mode))
            if blob
        )
    }
    for c in raw:
        target = None
        if c.status != "D" and c.new_mode == SYMLINK_MODE and c.new_blob:
            target = canonical.blob_text(c.new_blob, limit=MAX_LINK_BYTES).text
        changes.append(
            nonexec.PathChange(
                path=c.path,
                status=c.status,
                new_mode=None if c.status == "D" else c.new_mode,
                old_mode=None if c.status == "A" else c.old_mode,
                symlink_target=target,
            )
        )
        if prot.is_pyproject(c.path) or prot.is_package_json(c.path):
            pair = _pyproject_pair(canonical, c)
            if pair is not None:
                pyproject_texts[c.path] = pair
    failures = nonexec.check_card(
        changes,
        spec,
        acceptance_paths=acc,
        build_diff=build_diff,
        base_symlinks=base_symlinks,
        pyproject_texts=pyproject_texts,
        extra_test_globs=collect.test_globs,
        extra_test_paths=doctest_files,
        plugin_modules=collect.plugins,
        test_roots=collect.test_roots,
        shadow_names=shadow_names,
    )

    added = parse_added(canonical.diff_text(from_tree, to_tree))
    to_entries = canonical.ls_tree(to_tree)
    files: dict[str, bytes] = {}
    changed_lines: dict[str, tuple[str, ...]] = {}
    line_numbers: dict[str, tuple[int, ...]] = {}
    too_large: list[CheckFailure] = []
    for c in raw:
        if c.status == "D" or c.new_mode not in (FILE_MODE, EXEC_MODE) or not c.new_blob:
            continue
        head = canonical.blob_text(c.new_blob, limit=SNIFF_BYTES)
        lang = language(c.path)
        code = lang is not None
        if head.binary:
            if code:
                # A NUL hides a code file from the scan and from the judge's diff (git shows
                # a binary patch); no runner needs one, so it fails instead of being skipped.
                too_large.append(CheckFailure("binary_code", c.path, static.BINARY_CODE_KO))
            continue  # other binary files are skipped (secrets and tripwires read text)
        content = head.text.encode("utf-8")
        if lang == "python":
            # static.scan parses Python files whole (statements span lines), from the raw
            # bytes: a coding cookie decides how Python reads them, not UTF-8.
            if head.size > MAX_SCAN_CHARS:
                msg = "파일이 너무 커서 정적 검사를 끝까지 하지 못했습니다"
                too_large.append(CheckFailure("scan_too_large", c.path, msg))
                continue
            content = canonical.run(["cat-file", "blob", c.new_blob]).stdout
        if c.path in added:
            pairs = added[c.path]
            lines, cut = _cap_lines([text for _, text in pairs])
            changed_lines[c.path] = lines
            numbers = [n for n, _ in pairs[: len(lines)]]
            if all(n is not None for n in numbers):
                line_numbers[c.path] = tuple(n for n in numbers if n is not None)
            files[c.path] = content
        elif c.old_blob == c.new_blob:
            changed_lines[c.path] = ()  # mode-only change: no new line to read
            files[c.path] = content
            cut = False
        elif lang == "python":
            # No text hunk (a diff attribute such as -diff): the whole file is read.
            files[c.path] = content
            cut = False
        else:
            # The diff showed no text hunk although the content is text (a diff
            # attribute such as -diff): read the whole file, the strict side.
            full = canonical.blob_text(c.new_blob, limit=MAX_SCAN_CHARS)
            files[c.path] = full.text.encode("utf-8")
            cut = full.truncated
        if cut and code:
            too_large.append(
                CheckFailure("scan_too_large", c.path, "변경이 너무 커서 정적 검사를 끝까지 하지 못했습니다")
            )
    failures += static.scan(
        files,
        acceptance_paths=acc,
        changed_lines=changed_lines,
        test_ids=test_ids,
        added_line_numbers=line_numbers,
        local_modules=repo_module_names(to_entries) if files else None,
        runner_import_globs=collect.imports_product,
        repo_source=_repo_source(canonical, to_entries) if files and collect.imports_product else None,
        test_roots=collect.test_roots,
    )
    failures += too_large
    numstat = tuple(canonical.numstat(from_tree, to_tree))
    return NonExecResult(
        ok=not failures,
        failures=tuple(failures),
        changes=tuple(changes),
        changed_lines=changed_lines,
        numstat=numstat,
    )


def scope_violations(
    canonical: Canonical,
    *,
    card: Card | CardSpec,
    from_tree: str,
    to_tree: str,
    acceptance_paths: Sequence[str],
    collect: PytestCollect,
) -> tuple[tuple[str, str], ...]:
    """§8.1 item 1 path rules on ``from_tree`` -> ``to_tree`` (DN-03): the (rule, path)
    pairs of ``nonexec.path_rule_violations``. Reads the diff only, no blob, so it is
    cheap enough for every collector snapshot; ``collect`` is the start tree's
    ``pytest_collect`` (one per attempt). ``nonexec_stage`` after the run stays the
    canonical check."""
    changes = [
        nonexec.PathChange(
            path=c.path,
            status=c.status,
            new_mode=None if c.status == "D" else c.new_mode,
            old_mode=None if c.status == "A" else c.old_mode,
        )
        for c in canonical.changes(from_tree, to_tree)
    ]
    return nonexec.path_rule_violations(
        changes,
        _spec(card),
        acceptance_paths=acceptance_paths,
        extra_test_globs=collect.test_globs,
        plugin_modules=collect.plugins,
        test_roots=collect.test_roots,
    )


def _repo_source(canonical: Canonical, entries: Mapping[str, TreeEntry]) -> static.RepoSource:
    """The tree's Python files for ``static.scan`` (read on demand). P1a-DEFAULT: a file that
    is not a regular text file within ``MAX_SCAN_CHARS`` reads as None (strict)."""

    def read(path: str) -> bytes | None:
        entry = entries.get(path)
        if entry is None or entry.mode not in (FILE_MODE, EXEC_MODE):
            return None
        head = canonical.blob_text(entry.oid, limit=MAX_SCAN_CHARS)
        if head.truncated or head.binary:
            return None
        return canonical.run(["cat-file", "blob", entry.oid]).stdout

    return static.RepoSource(paths=tuple(entries), read=read)


def _pyproject_pair(canonical: Canonical, c: Change) -> tuple[str | None, str | None] | None:
    """(old, new) text of a changed pyproject.toml; None when a side is not plain readable text."""

    def side(blob: str | None, mode: str) -> tuple[bool, str | None]:
        if blob is None or mode == GITLINK_MODE:
            return True, None
        t = canonical.blob_text(blob, limit=MAX_PYPROJECT_BYTES)
        if t.truncated or t.binary or "\ufffd" in t.text:
            return False, None
        return True, t.text

    ok_old, old = side(c.old_blob, c.old_mode)
    ok_new, new = side(c.new_blob, c.new_mode)
    return (old, new) if ok_old and ok_new else None


def _cap_lines(lines: Sequence[str]) -> tuple[tuple[str, ...], bool]:
    out: list[str] = []
    total = 0
    for line in lines:
        total += len(line) + 1
        if total > MAX_SCAN_CHARS:
            return tuple(out), True
        out.append(line)
    return tuple(out), False


_C_ESCAPES = {
    ord("a"): 7,
    ord("b"): 8,
    ord("t"): 9,
    ord("n"): 10,
    ord("v"): 11,
    ord("f"): 12,
    ord("r"): 13,
    ord('"'): 34,
    ord("\\"): 92,
}


def _c_unquote(quoted: bytes) -> bytes | None:
    """Undo git's C-style path quoting (``"a\\303\\244.py"``); None when malformed."""
    if len(quoted) < 2 or quoted[:1] != b'"' or quoted[-1:] != b'"':
        return None
    body = quoted[1:-1]
    out = bytearray()
    i = 0
    while i < len(body):
        ch = body[i]
        if ch != 0x5C:
            out.append(ch)
            i += 1
            continue
        i += 1
        if i >= len(body):
            return None
        esc = body[i]
        if esc in _C_ESCAPES:
            out.append(_C_ESCAPES[esc])
            i += 1
        elif 0x30 <= esc <= 0x37:
            digits = body[i : i + 3]
            if len(digits) != 3 or any(not 0x30 <= d <= 0x37 for d in digits):
                return None
            out.append(int(digits, 8) & 0xFF)
            i += 3
        else:
            return None
    return bytes(out)


def _diff_name(raw: bytes) -> str | None:
    """Path of a ``+++ `` header line (after the marker), without the ``b/`` prefix."""
    if raw.endswith(b"\t"):
        raw = raw[:-1]  # git appends a tab to names that contain a space
    if raw.startswith(b'"'):
        unq = _c_unquote(raw)
        if unq is None:
            return None
        raw = unq
    if not raw.startswith(b"b/"):
        return None  # /dev/null: the file was deleted
    return os.fsdecode(raw[2:])


def parse_added_lines(diff: bytes) -> dict[str, list[str]]:
    """Added lines per path of a ``diff-tree -p`` patch (``gitops.Canonical.diff_text``).

    Only files with a text hunk header (``+++ b/<path>``) appear; binary
    patches, deletions and mode-only changes do not. Header lines are only
    read before a file's first ``@@``, so an added line that starts with
    ``++`` is content. Lines are decoded as UTF-8 with replacement.
    """
    return {path: [text for _, text in pairs] for path, pairs in parse_added(diff).items()}


_HUNK = re.compile(rb"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")


def parse_added(diff: bytes) -> dict[str, list[tuple[int | None, str]]]:
    """``parse_added_lines`` with each added line's number in the new file (1-based, from
    the hunk headers; None after a header that does not parse)."""
    out: dict[str, list[tuple[int | None, str]]] = {}
    current: list[tuple[int | None, str]] | None = None
    in_hunk = False
    n: int | None = None
    for raw in diff.split(b"\n"):
        if raw.startswith(b"diff --git "):
            current, in_hunk = None, False
            continue
        if raw.startswith(b"@@"):
            # Inside a hunk every content line starts with " ", "+", "-" or "\\".
            m = _HUNK.match(raw)
            n = int(m.group(1)) if m else None
            in_hunk = True
            continue
        if not in_hunk:
            if raw.startswith(b"+++ "):
                name = _diff_name(raw[4:])
                current = out.setdefault(name, []) if name is not None else None
            continue
        if raw.startswith(b"+"):
            if current is not None:
                current.append((n, raw[1:].decode("utf-8", "replace").removesuffix("\r")))
            n = n + 1 if n is not None else None
        elif raw.startswith(b" "):
            n = n + 1 if n is not None else None
    return out


# ---------------------------------------------------------------------------
# Repository facts the non-executing checks need

#: pytest config files and the section holding pytest's options in each (ini files).
_PYTEST_INI = {
    "pytest.ini": "pytest",
    ".pytest.ini": "pytest",
    "tox.ini": "pytest",
    "setup.cfg": "tool:pytest",
}
#: TOML config files: pytest 9's own files (table ``pytest``) and pyproject.toml (``tool.pytest``).
_PYTEST_TOML = frozenset({"pytest.toml", ".pytest.toml", "pyproject.toml"})
#: Text files pytest's doctest plugin collects when no ``--doctest-glob`` is given.
DOCTEST_DEFAULT_GLOB = "test*.txt"
#: Names a ``python_files`` pattern is tried on: one matching both collects any module.
_ANY_MODULE_PROBES = ("x.py", "mod.py")
#: A doctest example line (``doctest.DocTestParser``: a ``>>>`` prompt after spaces).
_DOCTEST_PROMPT = re.compile(r"^[ \t]*>>>", re.MULTILINE)


@dataclass(frozen=True)
class PytestCollect:
    """What the tree's pytest config makes pytest collect besides ``checks.is_test_file``.

    ``test_globs``: ``python_files`` patterns, under the directories pytest
    searches. ``doctest_globs``: doctest text files there (``--doctest-glob``,
    default ``test*.txt``); such a file only holds tests when it has a ``>>>``
    example (``doctest_text_is_test``). ``imports_product``: where pytest
    imports product modules as tests (``--doctest-modules``, or a
    ``python_files`` pattern that matches any module), so they run inside the
    test process. ``plugins``: dotted modules a config's ``addopts`` or a pytest
    criterion loads with ``-p`` (pytest imports them at startup, §8.1 item 1).
    ``test_roots``: the directories pytest searches as globs, when the tree's root
    config sets ``testpaths`` and every search stays below a directory (else empty:
    the whole tree; ``checks.is_test_file``). ``stops_early``: some config's
    ``addopts`` stops the run at a failure (``-x``, ``--maxfail``; ``stops_early``).
    """

    test_globs: tuple[str, ...] = ()
    doctest_globs: tuple[str, ...] = ()
    imports_product: tuple[str, ...] = ()
    plugins: tuple[str, ...] = ()
    test_roots: tuple[str, ...] = ()
    stops_early: bool = False

    @property
    def globs(self) -> tuple[str, ...]:
        return self.test_globs + self.doctest_globs


@dataclass(frozen=True)
class _PytestConfig:
    python_files: tuple[str, ...]
    doctest_globs: tuple[str, ...]  # empty: the default
    testpaths: tuple[str, ...]
    doctest_modules: bool
    doctest_off: bool
    plugins: tuple[str, ...] = ()
    stops_early: bool = False


def pytest_collect(
    canonical: Canonical, tree: str, *, criteria: Iterable[DoneCriterion] = ()
) -> PytestCollect:
    """Read every pytest config file of ``tree`` (pytest.ini, .pytest.ini, tox.ini
    ``[pytest]``, setup.cfg ``[tool:pytest]``, pyproject.toml, pytest.toml).

    A config in directory D searches D/<testpath> for each ``testpaths`` entry
    (D without one); its patterns apply there only. A directory a pytest
    criterion names (``criteria``: the card's and the full test command) is
    searched too, with every config's patterns. Without a config at the tree
    root, pytest's defaults apply everywhere (``test*.txt``).

    P1a-DEFAULT: the strict side elsewhere. Every config file counts (pytest picks
    one per run), the patterns of ``-o python_files=...`` in ``addopts`` add to
    the ini value, and a ``testpaths`` entry that leaves D searches the whole
    tree. A pattern that matches any module (``*.py``, ``*``) adds the search
    directories to ``imports_product`` instead of naming test files: every
    module there is product code too, read by ``static`` with the module patch
    rules (like ``--doctest-modules``). A config that does not parse adds nothing (pytest
    refuses it too).
    """
    entries = canonical.ls_tree(tree)
    dirs = {p.rsplit("/", i)[0] for p in entries for i in range(1, p.count("/") + 1)}
    tests: set[str] = set()
    doctests: set[str] = set()
    imports_product: set[str] = set()
    root_config = False
    configs: list[_PytestConfig] = []
    searched: set[str] = set()
    for path, entry in entries.items():
        name = path.rsplit("/", 1)[-1]
        if entry.mode not in (FILE_MODE, EXEC_MODE) or (name not in _PYTEST_INI and name not in _PYTEST_TOML):
            continue
        text = canonical.blob_text(entry.oid, limit=MAX_PYPROJECT_BYTES)
        if text.truncated or text.binary:
            continue
        cfg = _pytest_config(name, text.text)
        if cfg is None:
            continue
        configs.append(cfg)
        here = path.rsplit("/", 1)[0] if "/" in path else ""
        root_config = root_config or here == ""
        roots = {_search_root(here, t) for t in cfg.testpaths} or {here}
        searched |= roots
        _add_patterns(
            tests, doctests, roots, cfg.python_files, None if cfg.doctest_off else cfg.doctest_globs
        )
        if _any_module(cfg.python_files) or (cfg.doctest_modules and not cfg.doctest_off):
            imports_product.update(f"{r}/**" if r else "**" for r in roots)
    if not root_config:
        doctests.add("**/" + DOCTEST_DEFAULT_GLOB)
    extra = _criterion_dirs(criteria, dirs)
    if extra:
        python_files = tuple(p for c in configs for p in c.python_files)
        globs = {g for c in configs if not c.doctest_off for g in c.doctest_globs or (DOCTEST_DEFAULT_GLOB,)}
        if not root_config:
            globs.add(DOCTEST_DEFAULT_GLOB)
        _add_patterns(tests, doctests, extra, python_files, tuple(sorted(globs)) or None)
        if any(_any_module(c.python_files) or (c.doctest_modules and not c.doctest_off) for c in configs):
            imports_product.update(f"{r}/**" if r else "**" for r in extra)
    plugins = {p for c in configs for p in c.plugins}
    plugins.update(p for c in criteria if c.runner == "pytest" for p in _plugin_args(c.argv))
    searched |= extra
    # P1a-DEFAULT (T8): known only with a root config and no criterion that picks another
    # config or imports by package name; a search of the whole tree ("") knows nothing.
    known = root_config and "" not in searched and not any(_picks_config(c) for c in criteria)
    return PytestCollect(
        tuple(sorted(tests)),
        tuple(sorted(doctests)),
        tuple(sorted(imports_product)),
        tuple(sorted(plugins)),
        tuple(f"{r}/**" for r in sorted(searched)) if known else (),
        stops_early=any(c.stops_early for c in configs),
    )


_CONFIG_OPTIONS = ("-c", "--config-file", "--rootdir", "--pyargs", "--inifile")


def _picks_config(c: DoneCriterion) -> bool:
    """A pytest criterion that names its own config, rootdir or package-name targets."""
    if c.runner != "pytest":
        return False
    for a in c.argv:
        if a in _CONFIG_OPTIONS or a.startswith(("--config-file=", "--rootdir=", "--inifile=")):
            return True
        if a.startswith("-c") and not a.startswith("--"):
            return True  # -c<file>
    return False


def pytest_test_globs(canonical: Canonical, tree: str) -> tuple[str, ...]:
    """Every glob of ``pytest_collect`` (python files and doctest text files)."""
    return pytest_collect(canonical, tree).globs


def _any_module(pattern_or_patterns: str | Iterable[str]) -> bool:
    """A ``python_files`` pattern that matches any module name (``*.py``, ``*``, ``*py``)."""
    if isinstance(pattern_or_patterns, str):
        p = pattern_or_patterns
        return "/" not in p and all(fnmatch.fnmatchcase(n, p) for n in _ANY_MODULE_PROBES)
    return any(_any_module(p) for p in pattern_or_patterns)


def _add_patterns(
    tests: set[str],
    doctests: set[str],
    roots: Iterable[str],
    python_files: Iterable[str],
    doctest_globs: Iterable[str] | None,
) -> None:
    """Add the patterns under each search root. ``doctest_globs``: empty for pytest's
    default, None for doctest off. Patterns matching any module are left out."""
    python_files = [p for p in python_files if not _any_module(p)]
    globs = list(doctest_globs) if doctest_globs is not None else []
    if doctest_globs is not None and not globs:
        globs = [DOCTEST_DEFAULT_GLOB]
    for root in roots:
        under = f"{root}/**/" if root else "**/"
        tests.update(under + p for p in python_files)
        doctests.update(under + g for g in globs)


def _search_root(here: str, testpath: str) -> str:
    """``testpath`` of a config in ``here`` as a repo path ("" for the whole tree). Empty
    and "." segments go, as in pytest's own path join: "tests/./unit" and "tests//unit"
    are tests/unit (kept, they made test globs no repo path matches)."""
    t = testpath.strip().replace("\\", "/")
    parts = [p for p in t.split("/") if p not in ("", ".")]
    if t.startswith("/") or ".." in parts:
        return ""  # leaves the config's directory: the strict side
    if not parts:
        return here
    t = "/".join(parts)
    return f"{here}/{t}" if here else t


def _criterion_dirs(criteria: Iterable[DoneCriterion], dirs: set[str]) -> set[str]:
    """Directories of the tree that pytest criteria name as arguments ("" for ``.``)."""
    out: set[str] = set()
    for c in criteria:
        if c.runner != "pytest":
            continue
        for arg in _pytest_path_args(c.argv):
            path = arg.split("::", 1)[0]
            norm = path.removeprefix("./").rstrip("/")
            if norm in ("", ".") and path:
                out.add("")
            elif norm in dirs:
                out.add(norm)
    return out


def _plugin_args(opts: Sequence[str]) -> Iterator[str]:
    """Modules ``-p NAME`` / ``-pNAME`` loads (``-p no:NAME`` disables one instead)."""
    for i, opt in enumerate(opts):
        if opt == "-p":
            value = opts[i + 1] if i + 1 < len(opts) else ""
        elif opt.startswith("-p") and not opt.startswith("--"):
            value = opt[2:].removeprefix("=")
        else:
            continue
        if value and not value.startswith("no:"):
            yield value


def _pytest_path_args(argv: Sequence[str]) -> Iterator[str]:
    """Positional arguments of a pytest argv (values of ``_PYTEST_VALUE_OPTIONS`` skipped)."""
    prev = ""
    for arg in argv:
        value, prev = (None if prev in _PYTEST_VALUE_OPTIONS or arg.startswith("-") else arg), arg
        if value is not None:
            yield value


def doctest_text_is_test(canonical: Canonical, oid: str | None) -> bool:
    """Whether a doctest text blob holds an example. P1a-DEFAULT: a blob that is not
    plain UTF-8 text within ``MAX_SCAN_CHARS`` counts as one (the strict side)."""
    if not oid:
        return False
    text = canonical.blob_text(oid, limit=MAX_SCAN_CHARS)
    if text.truncated or text.binary or "\ufffd" in text.text:
        return True
    return _DOCTEST_PROMPT.search(text.text) is not None


def _as_list(value: object, *, args: bool) -> list[str]:
    if isinstance(value, str):
        return shlex.split(value) if args else value.split()
    if isinstance(value, list):
        return [v for v in value if isinstance(v, str)]
    return []


def _patterns(items: Iterable[str]) -> tuple[str, ...]:
    return tuple(x.strip() for x in items if x.strip() and not x.strip().startswith("/"))


def _pytest_config(name: str, text: str) -> _PytestConfig | None:
    """The collection settings of one config file; None when it is not a pytest config
    (tox.ini without ``[pytest]``, ...) or does not parse."""
    tables: list[Mapping[str, object]] = []
    try:
        if name in _PYTEST_INI:
            cp = configparser.ConfigParser(interpolation=None, strict=False)
            cp.read_string(text)
            if cp.has_section(_PYTEST_INI[name]):
                tables.append(dict(cp.items(_PYTEST_INI[name])))
            elif name not in ("pytest.ini", ".pytest.ini"):
                return None  # pytest.ini is the config even without the section
        else:
            data = tomllib.loads(text)
            table = data.get("tool", {}).get("pytest") if name == "pyproject.toml" else data.get("pytest")
            if isinstance(table, dict):
                tables.append(table)
                if isinstance(table.get("ini_options"), dict):
                    tables.append(table["ini_options"])
            elif name == "pyproject.toml":
                return None
        python_files: list[str] = []
        doctest_globs: list[str] = []
        testpaths: list[str] = []
        plugins: list[str] = []
        modules = off = stops = False
        for t in tables:
            python_files += _as_list(t.get("python_files"), args=False)
            testpaths += _as_list(t.get("testpaths"), args=False)
            opts = _as_list(t.get("addopts"), args=True)
            plugins += _plugin_args(opts)
            stops = stops_early(PYTEST, opts, stops)
            for i, opt in enumerate(opts):
                nxt = opts[i + 1] if i + 1 < len(opts) else ""
                modules = modules or opt == "--doctest-modules"
                off = off or (opt == "-p" and nxt == "no:doctest") or opt == "-pno:doctest"
                if opt.startswith("--doctest-glob="):
                    doctest_globs.append(opt.split("=", 1)[1])
                elif opt == "--doctest-glob":
                    doctest_globs.append(nxt)
                else:
                    over = nxt if opt in ("-o", "--override-ini") else ""
                    over = opt.split("=", 1)[1] if opt.startswith("--override-ini=") else over
                    over = opt[2:] if opt.startswith("-o") and len(opt) > 2 else over
                    key, _, value = over.partition("=")
                    if key.strip() == "python_files":
                        python_files += value.split()
                    elif key.strip() == "testpaths":
                        testpaths += value.split()
        return _PytestConfig(
            python_files=_patterns(python_files),
            doctest_globs=_patterns(doctest_globs),
            testpaths=tuple(t for t in testpaths if t.strip()),
            doctest_modules=modules,
            doctest_off=off,
            plugins=tuple(plugins),
            stops_early=stops,
        )
    except (configparser.Error, tomllib.TOMLDecodeError, ValueError, AttributeError):
        return None


def repo_module_names(entries: Iterable[str]) -> frozenset[str]:
    """Top-level names a Python file of the repository can import another one by.

    A directory or file stem on the path of a ``.py``/``.pyi`` file counts when no
    directory above it is a package (has ``__init__.py``): the tree root, ``src/``,
    or a test directory pytest puts on sys.path. Inside a package a name is only
    reachable as ``pkg.name`` (review round 3, T16: ``app/llm/openai.py`` makes
    ``app`` a repository module, not the ``openai`` SDK).
    P1a-DEFAULT: standard-library names are left out, so ``sys.excepthook = ...`` never
    counts as patching the repository, unless the tree defines that module itself (a
    file stem, or a package) at such a place: then the import finds the tree's."""
    paths = [p for p in entries if p.endswith((".py", ".pyi"))]
    packages = {
        p.rsplit("/", 1)[0]
        for p in paths
        if "/" in p and p.rsplit("/", 1)[1] in ("__init__.py", "__init__.pyi")
    }
    out: set[str] = set()
    defined: set[str] = set()
    for path in paths:
        parts = path.split("/")
        names = [*parts[:-1], parts[-1].rsplit(".", 1)[0]]
        for i, seg in enumerate(names):
            if any("/".join(parts[:j]) in packages for j in range(1, i + 1)):
                break
            if not seg.isidentifier():
                continue
            out.add(seg)
            if i == len(names) - 1 or "/".join(parts[: i + 1]) in packages:
                defined.add(seg)
    return frozenset(out - (sys.stdlib_module_names - defined) - {"__init__"})


# ---------------------------------------------------------------------------
# R2 tree export


class _Blobs:
    """Raw object contents through one ``git cat-file --batch``: no filters, no attributes."""

    def __init__(self, canonical: Canonical) -> None:
        self._canonical = canonical
        self._stack = contextlib.ExitStack()
        self._proc = None

    def __enter__(self) -> _Blobs:
        c = self._canonical
        self._proc = self._stack.enter_context(
            c.git.stream(["cat-file", "--batch"], git_dir=c.path, stdin=True, timeout=SLOW_TIMEOUT)
        )
        return self

    def __exit__(self, *exc: object) -> bool | None:
        return self._stack.__exit__(*exc)

    def read(self, oid: str) -> bytes:
        proc = self._proc
        assert proc is not None and proc.stdin is not None and proc.stdout is not None
        proc.stdin.write(oid.encode("ascii") + b"\n")
        proc.stdin.flush()
        header = proc.stdout.readline().split()
        if len(header) != 3 or header[0].decode("ascii", "replace") != oid or header[1] != b"blob":
            raise TreeTarError(f"git 개체를 읽지 못했습니다: {oid}")
        size = int(header[2])
        chunks: list[bytes] = []
        left = size
        while left:
            chunk = proc.stdout.read(min(left, 1 << 20))
            if not chunk:
                raise TreeTarError("git 개체를 끝까지 읽지 못했습니다")
            chunks.append(chunk)
            left -= len(chunk)
        if proc.stdout.read(1) != b"\n":
            raise TreeTarError("git 개체 출력 형식이 맞지 않습니다")
        return b"".join(chunks)


def _tar_parts(path: str) -> list[str]:
    parts = path.split("/")
    for comp in parts:
        if comp in ("", ".", "..") or "\0" in comp or comp.casefold() == ".git":
            raise TreeTarError(f"묶을 수 없는 경로가 트리에 있습니다: {path!r}")
    return parts


def write_tree_tar(
    canonical: Canonical, tree: str, dest: Path | str, *, max_bytes: int = MAX_TREE_BYTES
) -> int:
    """Write the files of ``tree`` as an uncompressed tar at ``dest`` (created, mode 0600).

    The tar is built in Python from the blobs (``cat-file --batch``), not
    with ``git archive``: archive honours ``export-ignore`` / ``export-subst``
    from in-tree ``.gitattributes``, which would let a tree hide or rewrite a
    file in the R2 copy. No work tree is read and no symlink is followed:
    symlinks become symlink members with their stored target, gitlinks empty
    directories, files 0644 or 0755. Returns the content bytes written;
    raises ``TreeTarError`` above ``max_bytes`` (the R2 backend's own cap).
    """
    entries = canonical.ls_tree(tree)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    fd = os.open(dest, flags, 0o600)
    mtime = int(time.time())
    total = 0
    dirs: set[str] = set()
    with (
        os.fdopen(fd, "wb") as fh,
        tarfile.open(
            fileobj=fh, mode="w", format=tarfile.PAX_FORMAT, encoding="utf-8", errors="surrogateescape"
        ) as tf,
        _Blobs(canonical) as blobs,
    ):

        def add_dir(name: str) -> None:
            if name in dirs:
                return
            info = tarfile.TarInfo(name)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            info.mtime = mtime
            tf.addfile(info)
            dirs.add(name)

        for path, entry in entries.items():
            parts = _tar_parts(path)
            for i in range(1, len(parts)):
                add_dir("/".join(parts[:i]))
            if entry.mode == GITLINK_MODE:
                add_dir(path)
                continue
            data = blobs.read(entry.oid)
            total += len(data)
            if total > max_bytes:
                raise TreeTarError(f"테스트할 파일 묶음이 너무 큽니다 (상한 {max_bytes}바이트)")
            info = tarfile.TarInfo(path)
            info.mtime = mtime
            if entry.mode == SYMLINK_MODE:
                info.type = tarfile.SYMTYPE
                info.linkname = os.fsdecode(data)
                tf.addfile(info)
            else:
                info.size = len(data)
                info.mode = 0o755 if entry.mode == EXEC_MODE else 0o644
                tf.addfile(info, io.BytesIO(data))
    return total


@contextlib.contextmanager
def tree_tar(canonical: Canonical, tree: str, tmp_dir: Path | str) -> Iterator[Path]:
    """A private temp dir (0700) under ``tmp_dir`` holding ``tree.tar``; removed on exit."""
    d = tempfile.mkdtemp(prefix="orch-r2tar-", dir=tmp_dir)
    try:
        path = Path(d) / "tree.tar"
        write_tree_tar(canonical, tree, path)
        yield path
    finally:
        shutil.rmtree(d, ignore_errors=True)


# ---------------------------------------------------------------------------
# R2 runs


@dataclass(frozen=True, kw_only=True)
class R2Plan:
    """Where and how R2 jobs run (§7.1 R2). The manager builds it from hosts.toml."""

    backend: R2Backend
    image: str  # hosts.toml r2_image
    memory_mb: int
    cpus: float
    pids_limit: int
    timeout_s: float  # per job
    workdir: str = "/work"
    junit_dir: str = crit.DEFAULT_JUNIT_DIR
    #: hosts.toml key of the place and the image id its readiness check saw (DN-19); a
    #: check result is only reused for the same place and image (DN-13).
    host_id: str = ""
    image_id: str | None = None
    #: Import-shadow names measured on that image (DN-32); None: the built-in lists only.
    shadow_names: tuple[str, ...] | None = None


@dataclass(frozen=True, kw_only=True)
class CommandRun:
    """One criterion's command in one R2 job."""

    criterion: DoneCriterion
    argv: tuple[str, ...]  # as run, with the injected JUnit flags
    exit_code: int | None
    timed_out: bool
    report: JUnitReport | None
    #: Why ``report`` is None (Korean, manager-written).
    junit_problem_ko: str | None = None
    duration_s: float = 0.0


@dataclass(frozen=True, kw_only=True)
class JobRuns:
    job_id: str
    runs: tuple[CommandRun, ...]
    infra_error: str | None = None
    timed_out: bool = False
    cleanup_error: str | None = None

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out


#: Exit codes of ``docker exec`` when the command cannot be started or found.
_EXEC_FAILED = (126, 127)
#: 128 + SIGKILL: what the kernel's OOM killer (the R2 memory cap) leaves behind.
_KILLED = 137
#: P1a-DEFAULT: characters of a test command's stderr kept with "no JUnit" in the
#: next worker's handoff (the judge sees only the masked code, _MASKED_FOR_JUDGE).
_STDERR_IN_HANDOFF = 400


def run_job(
    r2: R2Plan,
    canonical: Canonical,
    *,
    tree: str,
    criteria: Sequence[DoneCriterion],
    job_id: str,
    tmp_dir: Path | str,
    check_output: bool = True,
) -> JobRuns:
    """Run ``criteria`` on a copy of ``tree`` in one R2 job and parse each JUnit file.

    JUnit paths are injected per command (``criteria.random_junit_path``,
    §3.1 v4). Infra problems (backend error, R2 timeout, tree too large, a
    criterion the injector refuses) come back as ``infra_error`` /
    ``timed_out``; a missing or unreadable JUnit file is not infra (worker
    code runs in that process) and leaves ``report`` None with a reason.
    ``check_output``: compare a pytest JUnit file with pytest's own output
    (``pytest_output_problem``); False for the base tree (merged code: only a
    candidate can rewrite its result file).
    """
    criteria = tuple(criteria)
    try:
        plans = [crit.inject_junit(c, crit.random_junit_path(r2.junit_dir)) for c in criteria]
    except crit.CriterionRefused as e:
        # P1a-DEFAULT: intake dry-runs the injection, so this is a manager-side problem.
        return JobRuns(job_id=job_id, runs=(), infra_error=f"기준을 실행할 수 없습니다: {e}")
    try:
        with tree_tar(canonical, tree, tmp_dir) as tar:
            job = R2Job(
                job_id=job_id,
                tree_tar=tar,
                commands=tuple(plans),
                timeout_s=r2.timeout_s,
                memory_mb=r2.memory_mb,
                cpus=r2.cpus,
                pids_limit=r2.pids_limit,
                image=r2.image,
                workdir=r2.workdir,
            )
            try:
                result: R2Result = r2.backend.run(job)
            except Exception as e:
                # A backend bug must never be read as the worker's failure.
                return JobRuns(job_id=job_id, runs=(), infra_error=f"R2 실행 장소 오류 ({type(e).__name__})")
    except TreeTarError as e:
        return JobRuns(job_id=job_id, runs=(), infra_error=str(e))

    runs: list[CommandRun] = []
    timed_out = False
    for i, (criterion, plan) in enumerate(zip(criteria, plans, strict=True)):
        cr = result.results[i] if i < len(result.results) else None
        if cr is None or cr.timed_out or cr.exit_code is None:
            # A command that never ended: the job's time ran out, unless the backend
            # already reported an infra error, which then explains the missing result.
            ran_out = result.infra_error is None
            timed_out = timed_out or ran_out
            runs.append(
                CommandRun(
                    criterion=criterion,
                    argv=plan.argv,
                    exit_code=None,
                    timed_out=ran_out,
                    report=None,
                    junit_problem_ko="명령이 끝나지 않았습니다"
                    if ran_out
                    else "실행 장소 오류로 결과가 없습니다",
                    duration_s=cr.duration_s if cr else 0.0,
                )
            )
            continue
        report: JUnitReport | None = None
        problem: str | None = None
        if cr.junit is None:
            problem = cr.junit_error or "JUnit 파일이 만들어지지 않았습니다"
            if cr.exit_code in _EXEC_FAILED:
                problem += f" (종료 코드 {cr.exit_code}: 테스트 실행 파일이 R2 이미지에 없을 수 있습니다)"
            elif cr.exit_code == _KILLED:
                problem += (
                    f" (종료 코드 {cr.exit_code}: R2 메모리 상한 {r2.memory_mb}MiB나 "
                    f"프로세스 수 상한 {r2.pids_limit}개에 걸려 강제로 끝났을 수 있습니다)"
                )
            elif cr.exit_code != 0:
                problem += f" (종료 코드 {cr.exit_code})"
            err = " | ".join(line.strip() for line in cr.stderr_tail.strip().splitlines() if line.strip())
            if err:
                problem += f" stderr 끝부분: {err[-_STDERR_IN_HANDOFF:]}"
        else:
            try:
                report = parse_junit(cr.junit, runner=plan.runner)
            except JUnitError as e:
                problem = str(e)
            if report is not None and report.format == PYTEST:
                problem = pytest_output_problem(report, cr.stdout_tail) if check_output else None
                if problem is not None:
                    report = None
                else:
                    report = replace(report, deselected=pytest_deselected(cr.stdout_tail))
        runs.append(
            CommandRun(
                criterion=criterion,
                argv=plan.argv,
                exit_code=cr.exit_code,
                timed_out=False,
                report=report,
                junit_problem_ko=problem,
                duration_s=cr.duration_s,
            )
        )
    return JobRuns(
        job_id=job_id,
        runs=tuple(runs),
        infra_error=result.infra_error,
        timed_out=timed_out,
        cleanup_error=result.cleanup_error,
    )


def _strip_params(tid: str) -> str:
    head, sep, last = tid.rpartition("::")
    if last.endswith("]") and "[" in last:
        last = last[: last.index("[")]
    return head + sep + last


def _assign_ids(required: Sequence[str], reports: Sequence[JUnitReport | None]) -> list[list[str]]:
    """Split required test ids over the criteria whose report collected them.

    An id no report collected goes to the first criterion, whose check then
    names it as not collected.
    """
    per: list[list[str]] = [[] for _ in reports]
    if not per:
        return per
    for rid in required:
        hits = [i for i, r in enumerate(reports) if r is not None and crit.match_test_ids(rid, r)]
        for i in hits or [0]:
            per[i].append(rid)
    return per


def tests_min_shortfall(acc: CriteriaOutcome, required_test_ids: Sequence[str]) -> str | None:
    """``argv ran/tests_min`` of each failing criterion when fewer tests than ``tests_min``
    ran is the only reason any criterion failed (no collection error, failure, skip, missing
    or failing required id, JUnit problem); else None. pytest's "no tests collected" exit
    (5) with nothing run is part of the shortfall."""
    if acc.ok or acc.infra or acc.junit_problems_ko or len(acc.results) != len(acc.runs):
        return None
    assigned = _assign_ids(required_test_ids, [r.report for r in acc.runs])
    short: list[str] = []
    for run, res, ids in zip(acc.runs, acc.results, assigned, strict=True):
        if res.passed:
            continue
        exp = run.criterion.expect
        ran = res.counts.get("ran", 0)
        if run.report is None or ran >= exp.tests_min:
            return None
        exit_code = run.exit_code
        if run.criterion.runner == "pytest" and exit_code == 5 and ran == 0:
            exit_code = 0
        lenient = replace(run.criterion, expect=replace(exp, tests_min=0))
        if not crit.evaluate(lenient, run.report, required_test_ids=ids, exit_code=exit_code).passed:
            return None
        short.append(f"{shlex.join(run.criterion.argv)} {ran}/{exp.tests_min}")
    return "; ".join(short) or None


def _prefixed(reasons: Iterable[str], index: int, total: int) -> list[str]:
    return [f"기준 {index + 1}: {r}" if total > 1 else r for r in reasons]


@dataclass(frozen=True, kw_only=True)
class CriteriaOutcome:
    """§8.1 item 3: the card's done_criteria on the acceptance check tree."""

    ok: bool
    runs: tuple[CommandRun, ...] = ()
    results: tuple[crit.CriterionResult, ...] = ()
    reasons_ko: tuple[str, ...] = ()
    #: Why a JUnit file was missing or refused. May quote the file (worker-writable): handoff only.
    junit_problems_ko: tuple[str, ...] = ()
    infra_error: str | None = None
    timed_out: bool = False
    cleanup_error: str | None = None

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out

    def counts(self) -> dict[str, int]:
        return _sum_counts(r.report for r in self.runs)


def _sum_counts(reports: Iterable[JUnitReport | None]) -> dict[str, int]:
    total: dict[str, int] = {}
    for r in reports:
        if r is None:
            continue
        for k, v in r.counts().items():
            total[k] = total.get(k, 0) + v
    total["ran"] = total.get("passed", 0) + total.get("failed", 0) + total.get("errors", 0)
    return total


def run_criteria(
    r2: R2Plan,
    canonical: Canonical,
    *,
    tree: str,
    criteria: Sequence[DoneCriterion],
    required_test_ids: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
) -> CriteriaOutcome:
    """Run ``criteria`` on ``tree`` in one R2 job and judge each with ``criteria.evaluate``.

    ``required_test_ids`` (the card's acceptance test ids) are split over the
    criteria that collected them. ``job_id`` is used as given and must be
    unique among R2 jobs running at the same time (the container is named
    after it). Infra problems are kept apart from task failures.
    """
    criteria = tuple(criteria)
    if not criteria:
        return CriteriaOutcome(ok=True)
    job = run_job(r2, canonical, tree=tree, criteria=criteria, job_id=job_id, tmp_dir=tmp_dir)
    if job.infra:
        return CriteriaOutcome(
            ok=False,
            runs=job.runs,
            infra_error=job.infra_error,
            timed_out=job.timed_out,
            cleanup_error=job.cleanup_error,
        )
    assigned = _assign_ids(required_test_ids, [r.report for r in job.runs])
    results: list[crit.CriterionResult] = []
    reasons: list[str] = []
    for i, (run, ids_i) in enumerate(zip(job.runs, assigned, strict=True)):
        res = crit.evaluate(run.criterion, run.report, required_test_ids=ids_i, exit_code=run.exit_code)
        results.append(res)
        reasons += _prefixed(res.reasons_ko, i, len(job.runs))
    return CriteriaOutcome(
        ok=all(r.passed for r in results),
        runs=job.runs,
        results=tuple(results),
        reasons_ko=tuple(reasons),
        junit_problems_ko=_junit_problems(job.runs),
        cleanup_error=job.cleanup_error,
    )


def _junit_problems(runs: Sequence[CommandRun]) -> tuple[str, ...]:
    out: list[str] = []
    for i, run in enumerate(runs):
        if run.report is None and run.junit_problem_ko:
            out += _prefixed([run.junit_problem_ko], i, len(runs))
    return tuple(out)


# ---------------------------------------------------------------------------
# §8.1 item 3: the acceptance check tree


def acceptance_check_tree(
    canonical: Canonical,
    candidate_tree: str,
    *,
    pin_commit: str | None,
    acceptance_paths: Sequence[str],
    base_tree: str,
    lock_held: bool = False,
) -> str:
    """Candidate tree with the pinned acceptance originals and the base's test config (§8.1 item 3).

    Every path under ``acceptance_paths`` comes from ``pin_commit`` (absent
    there: removed), and every protected test-config file
    (``protected.TEST_CONFIG_GLOBS``: conftest, sitecustomize, pytest.ini,
    setup.cfg, tox.ini, jest/vitest config, ...) from ``base_tree``. Without a
    pin only the test config is laid over.

    P1a-DEFAULT: pyproject.toml is not overlaid (only its test tables are
    protected, and nonexec fails any change to them); the candidate's copy stays.
    """
    with _locked(canonical, lock_held):
        tree = canonical.tree_of(candidate_tree)
        if pin_commit is not None:
            if not acceptance_paths:
                raise ValueError("acceptance_paths is empty")
            tree = canonical.overlay(tree, pin_commit, acceptance_paths)
        return canonical.overlay(tree, base_tree, prot.TEST_CONFIG_GLOBS)


def without_new_test_files(
    canonical: Canonical,
    tree: str,
    *,
    base_tree: str,
    keep: Sequence[str],
    extra_test_globs: Sequence[str] = (),
    doctest_globs: Sequence[str] = (),
    test_roots: Sequence[str] = (),
    lock_held: bool = False,
) -> tuple[str, tuple[str, ...]]:
    """``tree`` without the test files (``checks.is_test_file``, ``extra_test_globs``,
    or ``doctest_globs`` holding an example) that are new against ``base_tree``.

    Paths under ``keep`` (the pin's acceptance paths) stay. Returns the tree
    and the dropped paths. P1a-DEFAULT, build cards (§8.1 items 3-4): a test
    file the card adds is neither a base-passing test (item 4) nor a pinned
    acceptance test (item 3), but pytest runs it in the same process as both,
    where it can patch the runner or the tests' modules in ways no static rule
    sees (``sys.modules[...]``). nonexec refuses such files (``test_added``),
    so this is a backstop: should a classification gap let one through, it
    still does not run in the check.
    """
    with _locked(canonical, lock_held):
        base = canonical.ls_tree(base_tree)
        entries = canonical.ls_tree(tree)
        dropped = tuple(
            p
            for p, e in entries.items()
            if p not in base
            and (
                is_test_file(p, test_roots=test_roots)
                or prot.matches_any(p, extra_test_globs, casefold=True)
                or (
                    prot.matches_any(p, doctest_globs, casefold=True)
                    and e.mode in (FILE_MODE, EXEC_MODE)
                    and doctest_text_is_test(canonical, e.oid)
                )
            )
            and not prot.matches_any(p, keep, casefold=True)
        )
        if not dropped:
            return canonical.tree_of(tree), ()
        gone = set(dropped)
        return canonical.write_tree({p: e for p, e in entries.items() if p not in gone}), dropped


#: pytest options whose next argument is a value, not a test path (P1a-DEFAULT list).
_PYTEST_VALUE_OPTIONS = frozenset(
    {
        "-k", "-m", "-o", "-p", "-c", "-W", "-r", "--override-ini", "--deselect", "--ignore",
        "--ignore-glob", "--rootdir", "--confcutdir", "--basetemp", "--maxfail", "--tb",
        "--durations", "--import-mode", "--log-level", "--log-file", "--doctest-glob",
    }
)  # fmt: skip


def unreachable_criterion_paths(
    canonical: Canonical,
    card: Card | CardSpec,
    *,
    tree: str,
    keep: Sequence[str],
    test_globs: Sequence[str] = (),
) -> list[str]:
    """Test paths a build card's pytest ``done_criteria`` name that no attempt can supply.

    A build card may not add test files (nonexec ``test_added``), so a criterion
    argument that is a test path (``checks.is_test_file`` or ``test_globs``,
    before any ``::``) and is neither a file nor a directory of ``tree`` (the
    start tree) can never pass: pytest stops with "file or directory not found".
    ``keep`` (the pin's acceptance paths) is no exemption (review round 3, T11):
    the start tree already holds every pinned file, and the pin cannot change
    while a build card may not add files under it (nonexec ``acceptance_modified``,
    ``acceptance.verify_hashes``), so a missing file there is just as missing.
    P1a-DEFAULT: only pytest criteria are read; values of options in
    ``_PYTEST_VALUE_OPTIONS`` are not paths.
    """
    spec = _spec(card)
    if spec.kind is not CardKind.BUILD:
        return []
    entries = canonical.ls_tree(tree)
    dirs = {p.rsplit("/", i)[0] for p in entries for i in range(1, p.count("/") + 1)}
    out: list[str] = []
    for c in spec.done_criteria:
        if c.runner != "pytest":
            continue
        for value in _pytest_path_args(c.argv):
            path = value.split("::", 1)[0].removeprefix("./").rstrip("/")
            if not path or path in entries or path in dirs:
                continue
            if (is_test_file(path) or prot.matches_any(path, test_globs, casefold=True)) and path not in out:
                out.append(path)
    return out


# ---------------------------------------------------------------------------
# §3.2 item 6: red check


@dataclass(frozen=True, kw_only=True)
class RedOutcome:
    ok: bool
    tree: str | None = None  # base + the test card's files: what ran
    runs: tuple[CommandRun, ...] = ()
    results: tuple[crit.RedResult, ...] = ()
    reasons_ko: tuple[str, ...] = ()
    junit_problems_ko: tuple[str, ...] = ()
    infra_error: str | None = None
    timed_out: bool = False
    cleanup_error: str | None = None

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out

    def counts(self) -> dict[str, int]:
        return _sum_counts(r.report for r in self.runs)


#: (build card id, its acceptance.paths, its acceptance.test_ids). A cancelled build card
#: comes with no ids: its pinned tests stay with no build (``schedule.build_card_pin``),
#: so only its paths count (``placement_problems``).
BuildTests = tuple[str, Sequence[str], Sequence[str]]


def placement_problems(
    canonical: Canonical,
    base_tree: str,
    tree: str,
    runs: Sequence[CommandRun],
    *,
    own_paths: Sequence[str],
    build_tests: Sequence[BuildTests],
) -> list[str]:
    """Tests the test card wrote where no build card carries them (T2/T4, §14).

    - A build card's required id whose cases all sit in files the test card wrote
      outside that build's acceptance paths: the build would miss it every attempt.
    - A failing case in a file the test card wrote under its own acceptance paths
      outside every build's paths (the shared area, data and helpers only) whose name
      is not a test name by default (``checks.runs_as_test``; a custom
      ``python_files`` such as ``check_*.py``): every build carries it, so it would
      ride to main red with the first build. Measured from the run's case ids, so
      the repo's own collection rules count (a doctest ``test*.txt`` too, U1). A file
      with a test name there holding tests is left behind by every build: not a
      strike (harmless to main).
    - A Python file the test card wrote there with a test name (``runs_as_test``) that
      held no case in the run (review round 4, U6): no build carries it, so a helper or
      data module named like a test (``test_data.py``) is missing in every build and
      each honest build fails three times; a test there that the criteria never ran
      reaches no build either. Only when a pytest run took part (its ids name files).

    Case ids whose first ``::`` part is not a file of the tree (Go packages, nextest
    binaries) are not placed. Files unchanged from the base are on main already.
    """
    if not any(tids for _bid, _paths, tids in build_tests):
        return []  # no live build card: nothing is carried
    entries = canonical.ls_tree(tree)
    base = canonical.ls_tree(base_tree)
    written = {f for f, e in entries.items() if base.get(f) != e}
    cases = [c for r in runs if r.report is not None for c in r.report.cases]

    def file_of(case_id: str) -> str | None:
        f = case_id.split("::", 1)[0] if "::" in case_id else None
        return f if f in entries else None

    failing = {f for c in cases if c.status in _RED and (f := file_of(c.id)) is not None}

    out: list[str] = []
    all_build_paths = [g for _bid, paths, _ids in build_tests for g in paths]
    for bid, paths, tids in build_tests:
        for tid in tids:
            files = {
                f
                for r in runs
                if r.report is not None
                for c in crit.match_test_ids(tid, r.report)
                if (f := file_of(c.id)) is not None
            }
            if files and not any(f not in written or path_in(f, paths) for f in files):
                out.append(
                    f"build 카드 {bid}의 수락 테스트 '{tid}'가 그 카드의 수락 테스트 경로"
                    f"({', '.join(paths)}) 밖({sorted(files)[0]})에 있습니다. 그 build 카드에는 "
                    "그 경로의 테스트만 실리므로 그 아래로 옮기세요"
                )
    shared = sorted(
        f
        for f in failing
        if f in written and path_in(f, own_paths) and not path_in(f, all_build_paths) and not runs_as_test(f)
    )
    if shared:
        out.append(
            f"실패하는 테스트가 어느 build 카드의 수락 테스트 경로에도 없는 파일({', '.join(shared[:5])})에 "
            "있습니다. 그 파일은 build 카드마다 함께 실려 처음 병합되는 카드와 main에 올라갑니다. "
            "이 카드 자신의 수락 테스트 경로에는 테스트가 읽는 데이터·도우미 파일만 둡니다. "
            "테스트는 그것을 돌리는 build 카드의 수락 테스트 경로 아래로 옮기고, 여러 build 카드에 "
            "걸친 테스트는 종단 수락 카드에 맡기세요"
        )
    if any(r.report is not None and r.report.format == PYTEST for r in runs):
        case_files = {f for c in cases if (f := file_of(c.id)) is not None}
        unplaced = sorted(
            f
            for f in written
            if path_in(f, own_paths)
            and not path_in(f, all_build_paths)
            and runs_as_test(f)
            and language(f) == "python"
            and f not in case_files
        )
        if unplaced:
            out.append(
                f"테스트 파일 이름인 파일({', '.join(unplaced[:5])})이 어느 build 카드의 수락 테스트 "
                "경로에도 없고, red 확인에서 테스트가 나오지 않았습니다. 이런 이름의 파일은 어느 build "
                "카드에도 실리지 않아, 그것을 읽는 수락 테스트는 build 카드에서 실패합니다. 테스트가 읽는 "
                "도우미·데이터라면 테스트 이름이 아닌 이름(예: cases.py)으로 바꾸고, 테스트라면 그것을 "
                "돌리는 build 카드의 수락 테스트 경로 아래로 옮기세요"
            )
    return out


def red_check_stage(
    r2: R2Plan,
    canonical: Canonical,
    *,
    base_tree: str,
    test_result_tree: str,
    card: Card | CardSpec,
    required_test_ids: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
    acceptance_paths: Sequence[str] | None = None,
    build_tests: Sequence[BuildTests] = (),
    full_test: DoneCriterion | None = None,
    baseline_cache: MutableMapping[object, Baseline] | None = None,
    lock_held: bool = False,
) -> RedOutcome:
    """§3.2 item 6: the test card's tests on the base must be collected and fail (red).

    The tree run is ``base_tree`` with only the files under the test card's
    acceptance paths taken from ``test_result_tree`` (``acceptance_paths``:
    AP(T), every acceptance glob of the test card; default the card's
    ``owns_paths``, which intake keeps inside AP(T) and nonexec keeps the
    changes inside). ``base_tree`` is the test attempt's start tree, except for
    the goal-wide end-to-end card whose attempt started after a build card of the
    goal merged: then it is that start tree with the owns_paths of the goal's
    merged build cards as they were just before each merge (P1a-DEFAULT,
    2026-12-08; ``repos.e2e_red_base``). With the build on the attempt base its
    tests already pass there, so every retry would be refused as vacuous and the
    lineage held after three paid runs. Every other file stays, so other goals'
    tests under a shared directory still collect and U7 below still sees them.
    ``required_test_ids``: the build cards' acceptance ids for this test card
    (plus its own); they are split over the card's criteria.

    P1a-DEFAULT: a criterion left without required ids (the goal-wide
    end-to-end card when the manager passes none, or a second criterion no id
    points at) requires every test it collected to fail, so no collected test
    of a test card may already pass.

    ``build_tests``: (build card id, its acceptance paths, its test ids) of each
    build card naming this test card. A build carries only the tests under its own
    paths (``schedule.build_card_pin``), so the run's case ids also show a misplaced
    test (``placement_problems``): one test-card strike the test worker can fix,
    instead of three build strikes or a red test reaching main with the first build.

    ``full_test`` / ``baseline_cache`` (review round 4, U7): when the card changed or
    removed files of the base and everything else passed, the full test runs on the
    base (cached like ``full_test_stage``) and on the tree. A test passing on the base
    in such a file that the tree no longer runs, or skips, fails the red check: every
    build carrying the file must keep it passing (§8.1 item 4) and cannot change it,
    so no build could ever merge. A test rewritten in place to fail is fine (red).
    """
    spec = _spec(card)
    globs = tuple(acceptance_paths) if acceptance_paths is not None else tuple(spec.owns_paths)
    if not globs:
        raise ValueError("red check needs the test card's acceptance paths")
    with _locked(canonical, lock_held):
        base = canonical.tree_of(base_tree)
        tree = canonical.overlay(base, test_result_tree, globs)
    if tree == base:
        return RedOutcome(
            ok=False, tree=tree, reasons_ko=("test 카드가 수락 테스트 경로에 쓴 파일이 없습니다",)
        )
    if not spec.done_criteria:
        return RedOutcome(ok=False, tree=tree, reasons_ko=("red 확인에 쓸 done_criteria가 없습니다",))
    job = run_job(r2, canonical, tree=tree, criteria=spec.done_criteria, job_id=job_id, tmp_dir=tmp_dir)
    if job.infra:
        return RedOutcome(
            ok=False,
            tree=tree,
            runs=job.runs,
            infra_error=job.infra_error,
            timed_out=job.timed_out,
            cleanup_error=job.cleanup_error,
        )
    assigned = _assign_ids(required_test_ids, [r.report for r in job.runs])
    results: list[crit.RedResult] = []
    reasons: list[str] = []
    for i, (run, ids_i) in enumerate(zip(job.runs, assigned, strict=True)):
        wanted = ids_i or ([c.id for c in run.report.cases] if run.report is not None else [])
        res = crit.red_check(run.criterion, run.report, wanted)
        results.append(res)
        reasons += _prefixed(res.reasons_ko, i, len(job.runs))
    own = tuple(spec.acceptance.paths) if spec.acceptance is not None else ()
    misplaced = placement_problems(canonical, base, tree, job.runs, own_paths=own, build_tests=build_tests)
    reasons += misplaced
    ok = all(r.ok for r in results) and not misplaced
    cleanups = [job.cleanup_error] if job.cleanup_error else []
    if ok and full_test is not None and baseline_cache is not None:
        base_entries = canonical.ls_tree(base)
        touched = changed_files(canonical, base, tree, globs) & base_entries.keys()
        removed, infra = (
            _removed_base_tests(
                r2,
                canonical,
                base_tree=base,
                tree=tree,
                touched=touched,
                full_test=full_test,
                baseline_cache=baseline_cache,
                job_id=job_id,
                tmp_dir=tmp_dir,
                cleanups=cleanups,
            )
            if touched
            else ((), None)
        )
        if infra is not None:
            return RedOutcome(
                ok=False,
                tree=tree,
                runs=job.runs,
                infra_error=infra.infra_error,
                timed_out=infra.timed_out,
                cleanup_error="; ".join(cleanups) or None,
            )
        if removed:
            ok = False
            reasons.append(
                f"기준 SHA에서 통과하던 테스트를 이 카드가 지우거나 이름을 바꾸거나 건너뛰게 했습니다: "
                f"{_ids(list(removed))}. build 카드는 기준에서 통과하던 테스트가 모두 통과해야 병합되는데"
                "(§8.1 4번) 고정된 수락 테스트는 고칠 수 없어 어느 build 카드도 병합될 수 없습니다. "
                "기존 테스트는 이름을 그대로 두고, 바뀐 동작에 맞게 내용을 고치세요"
            )
    return RedOutcome(
        ok=ok,
        tree=tree,
        runs=job.runs,
        results=tuple(results),
        reasons_ko=tuple(reasons),
        junit_problems_ko=_junit_problems(job.runs),
        cleanup_error="; ".join(cleanups) or None,
    )


def changed_files(canonical: Canonical, base_tree: str, tree: str, globs: Sequence[str]) -> frozenset[str]:
    """Paths under ``globs`` that ``tree`` adds, changes or removes against ``base_tree``."""
    if not globs:
        return frozenset()
    base = canonical.ls_tree(base_tree)
    cur = canonical.ls_tree(tree)
    return frozenset(f for f in base.keys() | cur.keys() if base.get(f) != cur.get(f) and path_in(f, globs))


def _case_file(case_id: str) -> str:
    """The file part of a case id (a pytest load error is named by its path alone)."""
    return case_id.split("::", 1)[0]


def _removed_base_tests(
    r2: R2Plan,
    canonical: Canonical,
    *,
    base_tree: str,
    tree: str,
    touched: Iterable[str],
    full_test: DoneCriterion,
    baseline_cache: MutableMapping[object, Baseline],
    job_id: str,
    tmp_dir: Path | str,
    cleanups: list[str],
) -> tuple[tuple[str, ...], JobRuns | None]:
    """Full-test ids passing on ``base_tree`` in ``touched`` files that ``tree`` does not run
    or skips (U7), and the job that hit an R2 problem (None: measured, or not measurable).

    P1a-DEFAULT: a run without a JUnit report on either side is not measured here; the
    build checks then hold the card (``_pinned_failures``) instead of striking it.
    """

    def one(t: str, suffix: str) -> JobRuns:
        j = run_job(
            r2,
            canonical,
            tree=t,
            criteria=(full_test,),
            job_id=f"{job_id}-{suffix}",
            tmp_dir=tmp_dir,
            check_output=suffix != "fb",
        )
        if j.cleanup_error:
            cleanups.append(f"{j.job_id}: {j.cleanup_error}")
        return j

    files = set(touched)
    key = (canonical.tree_of(base_tree), full_test)
    baseline = baseline_cache.get(key)
    if baseline is None:
        j = one(base_tree, "fb")
        if j.infra:
            return (), j
        if j.runs[0].report is None:
            return (), None
        baseline = Baseline(report=j.runs[0].report)
        baseline_cache[key] = baseline
    wanted = [
        c.id for c in baseline.report.cases if c.status is CaseStatus.PASSED and _case_file(c.id) in files
    ]
    if not wanted:
        return (), None
    j = one(tree, "fc")
    if j.infra:
        return (), j
    cand = j.runs[0].report
    if cand is None:
        return (), None
    return tuple(t for t in wanted if _status(cand, t) in (None, CaseStatus.SKIPPED)), None


# ---------------------------------------------------------------------------
# DN-18: the build preview at the test card's red check

#: Failure code of a placement problem the build preview found (the test card's red check).
PREVIEW_CODE = "build_preview"
#: P1a-DEFAULT (DN-18): what the preview holds a build card for, once its test card is
#: pinned and before any paid build. The checks after a build stay the backstop.
PREVIEW_UNMAKEABLE_KO = (
    "카드 문제: 이 카드의 수락 테스트가 가져오는 모듈이 시작 트리에 없고, 이 카드나 먼저 끝나는 "
    "카드의 owns_paths로도 만들 수 없습니다. owns_paths나 depends_on을 고치거나, 서드파티 모듈이면 "
    "R2 이미지에 넣어야 합니다"
)
PREVIEW_UNRUN_LISTED_KO = (
    "카드 문제: 이 카드의 done_criteria가 시작 트리에 있는 이 카드의 수락 테스트를 돌리지 않습니다. "
    "카드의 done_criteria를 고쳐야 합니다"
)
PREVIEW_MAIN_COLLECT_KO = (
    "카드 문제: 이 카드의 done_criteria가 시작 트리에서 불러오지 못하는 main의 테스트 파일을 모읍니다. "
    "카드의 done_criteria를 고쳐야 합니다"
)
#: Why a preview concluded nothing, or only part (stored with the result).
PREVIEW_NO_CRITERIA_KO = "done_criteria가 없어 미리 돌리지 않았습니다"
PREVIEW_UNREACHABLE_KO = "done_criteria가 시작 트리에 없는 테스트 경로를 가리켜 시작 전 검사에 맡겼습니다"
PREVIEW_STOPPED_KO = (
    "이 build가 만들 모듈을 아직 불러오지 못해 수집이 멈췄습니다. "
    "테스트 수와 수집 규칙은 build 뒤 검사에 맡깁니다"
)
PREVIEW_NO_JUNIT_KO = "JUnit 결과가 없는 기준이 있어 그 기준은 build 뒤 검사에 맡깁니다"
PREVIEW_EARLY_STOP_KO = (
    "첫 실패에서 멈추는 기준(-x, --maxfail, --bail, -failfast 등)이 있어 "
    "테스트 수와 수집 규칙은 build 뒤 검사에 맡깁니다"
)
PREVIEW_DEPS_PENDING_KO = (
    "이 카드가 기다리는 카드 중 시험 시도의 기준 SHA에 아직 없는 것이 있어 "
    "tests_min은 build 뒤 검사에 맡깁니다"
)
PREVIEW_UNKNOWN_MODULE_KO = (
    "가져오기 루트에 없는 새 최상위 모듈이 있어(다른 가져오기 경로나 이 build가 만들 수도 있음) "
    "그 테스트는 build 뒤 검사에 맡깁니다"
)


def stops_early(kind: str, argv: Sequence[str], stop: bool = False) -> bool:
    """DN-18: a test command of runner ``kind`` (``JUnitReport.format``) that stops at its
    first failure (or first few), so tests it collects may never run; ``stop``: the state
    before ``argv`` (a pytest config's ``addopts``). The last option wins.

    pytest ``-x`` / ``--exitfirst`` / ``--maxfail N`` (0: no limit), ``x`` in a group of
    short options before one that takes a value; jest ``-b`` / ``--bail``, vitest
    ``--bail N`` (0: no limit); go ``-failfast`` (gotestsum passes it after ``--``);
    nextest stops at the first failure unless ``--no-fail-fast`` / ``--max-fail all``.
    P1a-DEFAULT: options only; a runner's own config file (nextest's, jest's) is not read.
    """
    args = list(argv)
    if kind == GOTESTSUM:
        for a in args:
            name, eq, value = a.lstrip("-").partition("=")
            if a.startswith("-") and name == "failfast":
                stop = not eq or value.lower() in ("true", "t", "1")
        return stop
    if "--" in args:
        args = args[: args.index("--")]
    stop = stop or kind == NEXTEST
    for i, a in enumerate(args):
        nxt = args[i + 1] if i + 1 < len(args) else ""
        if kind == PYTEST:
            if a in ("-x", "--exitfirst"):
                stop = True
            elif a == "--maxfail" or a.startswith("--maxfail="):
                stop = (a.split("=", 1)[1] if "=" in a else nxt).strip() != "0"
            elif a.startswith("-") and not a.startswith("--") and a not in _PYTEST_VALUE_OPTIONS:
                for ch in a[1:]:
                    if ch == "x":
                        stop = True
                    if ch == "x" or ch in "kmrnWwpco":  # the rest is that option's value
                        break
        elif kind in (JEST, VITEST):
            if a == "-b" and kind == JEST:
                stop = True
            elif a == "--bail":
                stop = not nxt.isdigit() or nxt != "0"
            elif a.startswith("--bail="):
                stop = a.split("=", 1)[1] not in ("0", "false")
        elif kind == NEXTEST:
            if a in ("--no-fail-fast", "--nff"):
                stop = False
            elif a == "--fail-fast":
                stop = True
            elif a == "--max-fail" or a.startswith("--max-fail="):
                stop = not (a.split("=", 1)[1] if "=" in a else nxt).startswith("all")
    return stop


@dataclass(frozen=True, kw_only=True)
class PreviewOutcome:
    """DN-18: one build card's ``done_criteria`` on the start tree its test card's pin would
    give it, run in R2 before the pin (``build_preview``)."""

    build_id: str
    start_tree: str | None = None
    #: Something the test worker put where this build does not carry it (or a test that is
    #: not this build's to pass): the test card's red check fails with these, so its worker
    #: fixes them. Korean, manager-written with paths and test ids.
    placement_ko: tuple[str, ...] = ()
    #: The build card itself is wrong (criteria, owns, dependencies): held as a card problem
    #: once the test card is pinned, before any paid build.
    card_problems_ko: tuple[str, ...] = ()
    #: Modules a test could not import yet that this build, or a card it waits for, makes:
    #: expected red.
    expected_red: tuple[str, ...] = ()
    #: Why a rule was left to the checks after the build (None: every rule applied).
    unknown_ko: str | None = None
    counts: Mapping[str, int] = field(default_factory=dict)
    infra_error: str | None = None
    timed_out: bool = False
    cleanup_error: str | None = None

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out

    @property
    def ok(self) -> bool:
        return not self.infra and not self.placement_ko and not self.card_problems_ko

    @property
    def card_problem_ko(self) -> str | None:
        """The hold text: every card problem, most specific first."""
        return "; ".join(self.card_problems_ko) or None


class _Files:
    """A tree's file paths and the directories they make, for module lookups."""

    def __init__(self, files: Iterable[str]) -> None:
        self.files = frozenset(files)
        self.dirs = frozenset(p[: i + 1] for p in self.files for i, ch in enumerate(p) if ch == "/")

    def has_module(self, base: str) -> bool:
        return f"{base}.py" in self.files or f"{base}/__init__.py" in self.files or f"{base}/" in self.dirs


def _uniq(items: Iterable[str]) -> list[str]:
    return list(dict.fromkeys(items))


def _module_roots(case_file: str | None) -> tuple[str, ...]:
    """Roots a test's import may resolve from: the repo root, ``src/``, and the test file's
    own directories (pytest puts a test's rootless base directory on ``sys.path``)."""
    roots = list(acceptance.IMPORT_ROOTS)
    if case_file:
        parts = case_file.split("/")[:-1]
        roots += ["/".join(parts[:i]) + "/" for i in range(len(parts), 0, -1)]
    return tuple(dict.fromkeys(roots))


def preview_findings(
    runs: Sequence[CommandRun],
    *,
    build_id: str,
    listed: Sequence[str],
    own_paths: Sequence[str],
    carried_paths: Sequence[str],
    start_files: Iterable[str],
    pin_files: Iterable[str],
    written: Iterable[str],
    provided: Sequence[str],
    red_runs: Sequence[CommandRun],
    test_paths: Sequence[str] = (),
    config_stops_early: bool = False,
    deps_pending: bool = False,
) -> PreviewOutcome:
    """DN-18: what a build card's criteria runs on its start tree say, before any build.

    ``runs``: the build card's ``done_criteria`` on its start tree (the base with the
    pinned files it carries, ``carried_paths``). ``listed``: its acceptance test ids.
    ``pin_files``: every file of the whole pinned tree; ``written``: the files of it the
    test card wrote (changed against the base); ``provided``: owns globs of the build card
    and the cards it waits for; ``red_runs``: the test card's red check runs on the whole
    pinned tree (passed: everything collected, every required test failed in its body).
    ``test_paths``: AP(T), where only the test card writes; ``config_stops_early``: the
    base's pytest config stops a run at a failure; ``deps_pending``: a card the build
    waits for (not its test card) may still add tests the base lacks.

    A module a Python import error names (``junit.import_error``) is *expected* when
    ``provided`` (without the test card's own paths) may make it under a root the test
    may import it from (red until the build; P1a-DEFAULT: "cannot import name 'n' from
    'x'" too), *misplaced* when the whole pinned tree has it and this start tree does
    not (the test card put a helper where this build does not carry it), *unloadable* when
    the start tree has it and still "No module named" it, the *test card's* when it lies
    under ``test_paths`` below a top-level package a root has (a helper the test card left
    out or misnamed), *unknown* when no root has its top-level name but the trees have it
    elsewhere or ``provided`` may make it elsewhere (another import root such as pytest's
    ``pythonpath``, as the start check leaves such names alone), else *unmakeable* (third
    party missing from the image, or nothing makes it).

    Placement (the test worker fixes it; the test card's red check fails): a misplaced
    module or the test card's own; an unloadable module, a test file that does not load
    here, or a test (not listed) importing an unmakeable module, in a file the test card
    wrote; a listed test in a file this build does not carry, or one in a file the test
    card wrote that passes, skips or errors outside an import error here (red on the
    whole tree, not on what this build carries; a short id's match in main's files is the
    checks' after the build); a failing file the test card wrote that this build carries,
    its criteria never run and that holds none of its listed tests (it would ride to main
    red, §14).

    Card problem (the build card is held at the pin): a listed test importing an
    unmakeable module; a listed test in a file this build carries (or main has) that its
    criteria do not run; fewer collected tests than a criterion's ``tests_min``
    (P1a-DEFAULT: any status counts, as some may run only once the build exists); a main
    test file the criteria collect that does not load.

    A collection error stops pytest's whole session, so after one the missing-test,
    ``tests_min`` (of that run) and carried-file rules are left to the checks after the
    build; so is a run without a JUnit report, and a run that stops at its first failure
    (``stops_early``: before the build every listed test is red). ``deps_pending`` leaves
    ``tests_min`` to them too. Non-pytest reports get only the test-id and ``tests_min``
    rules. Import error texts are worker-written: a wrong reading only moves the finding
    between the test worker and the checks after the build.
    """
    start = _Files(start_files)
    pinned = _Files(pin_files)
    written_set = frozenset(written)

    def present(f: str) -> bool:
        """The file is in this start tree as the red runs saw it."""
        return f in start.files and (f not in written_set or path_in(f, carried_paths))

    # The owns that may make a module: the build's and its other dependencies'. The test
    # card's own (in ``provided`` as the build waits for it) make none: what it wrote is
    # pinned, so a module missing there is ``misplaced`` or its own (``test_card``). Build
    # and chore cards stay off every acceptance path (intake), so overlap tells them apart.
    builders = [g for g in provided if not any(prot.globs_may_overlap(g, t) for t in test_paths)]

    def elsewhere(top: str) -> bool:
        """A top-level name the trees have, or ``builders`` may make, below some directory."""
        if any(prot.globs_may_overlap(g, t) for g in builders for t in (f"**/{top}.py", f"**/{top}/**")):
            return True
        ends = (f"/{top}/", f"/{top}.py")
        return any(p.endswith(ends) for tree in (start, pinned) for p in (*tree.dirs, *tree.files))

    def kind(module: str, name: str, case_file: str | None) -> str:
        roots = _module_roots(case_file)
        if acceptance.module_makeable(module, builders, roots):
            return "expected"
        bases = acceptance.module_bases(module, roots)
        in_start = any(start.has_module(b) for b in bases)
        if not in_start and any(pinned.has_module(b) for b in bases):
            return "misplaced"
        if in_start and not name:
            return "unloadable"
        top = module.split(".", 1)[0]
        found = [r for r in roots if start.has_module(f"{r}{top}") or pinned.has_module(f"{r}{top}")]
        if test_paths and bases:
            rel = module.replace(".", "/")
            mine = (f"{r}{rel}{tail}" for r in found for tail in (".py", "/__init__.py"))
            if any(path_in(f, test_paths) for f in mine):
                return "test_card"
        if not found and bases and elsewhere(top):
            return "unknown"
        return "unmakeable"

    usable = [r.report for r in runs if r.report is not None and not r.timed_out]
    no_junit = len(usable) < len(runs)
    early = {
        id(r)
        for r in runs
        if r.report is not None
        and stops_early(r.report.format, r.criterion.argv, config_stops_early and r.report.format == PYTEST)
    }
    stopped = any(rep.collection_errors for rep in usable) or bool(early)
    listed_cases = {c.id for rep in usable for tid in listed for c in crit.match_test_ids(tid, rep)}
    expected: list[str] = []
    expected_stop = False
    misplaced: list[str] = []
    test_cards: list[str] = []
    unknown_mods: list[str] = []
    unloadable: list[str] = []
    bad_written: list[str] = []
    bad_main: list[str] = []
    unmakeable_listed: list[str] = []
    unmakeable_other: list[str] = []
    for rep in usable:
        python = rep.format == PYTEST
        named = {err: (module, name) for err, module, name in rep.collection_missing} if python else {}
        for err in rep.collection_errors:
            f = _case_file(err)
            module, name = named.get(err, ("", ""))
            k = kind(module, name, f) if module else None
            if k == "expected":
                expected.append(module)
                expected_stop = True
            elif k == "misplaced":
                misplaced.append(f"{module} ({f})")
            elif k == "test_card":
                test_cards.append(f"{module} ({f})")
            elif k == "unknown" and f in written_set:
                unknown_mods.append(module)
            elif f in written_set:
                bad_written.append(f)
            else:
                bad_main.append(err)
        if not python:
            continue
        for c in rep.cases:
            found = import_error(c.message) if c.status is not CaseStatus.PASSED else None
            if found is None:
                continue
            module, name = found
            f = _case_file(c.id)
            where = f"{module} ({f})"
            k = kind(module, name, f)
            if k == "expected":
                expected.append(module)
            elif k == "misplaced":
                misplaced.append(where)
            elif k == "unknown":
                unknown_mods.append(module)
            elif k == "test_card" and (c.id in listed_cases or f in written_set):
                test_cards.append(where)
            elif c.id in listed_cases and k == "unmakeable":
                unmakeable_listed.append(where)  # the start check's shape (UNBUILDABLE_IMPORT_KO)
            elif f not in written_set:
                continue  # main's own test: main's checks answer for it
            elif k == "unloadable":
                unloadable.append(where)
            else:
                unmakeable_other.append(f"{module} ({c.id})")

    not_carried: list[str] = []
    not_red: list[str] = []
    unrun_listed: list[str] = []
    for tid in listed:
        matches = [c for rep in usable for c in crit.match_test_ids(tid, rep)]
        for c in matches:
            if _case_file(c.id) not in written_set:
                continue  # a short id's match in main's tests: the checks after the build
            if c.status is CaseStatus.PASSED or c.xpass_strict:
                not_red.append(c.id)
            elif c.status in (CaseStatus.SKIPPED, CaseStatus.ERROR) and import_error(c.message) is None:
                not_red.append(c.id)
        if matches or stopped or no_junit:
            continue
        where = {
            _case_file(c.id)
            for r in red_runs
            if r.report is not None
            for c in crit.match_test_ids(tid, r.report)
        }
        if any(present(f) for f in where):
            unrun_listed.append(tid)
        elif any(f in pinned.files for f in where):
            not_carried.append(tid)

    short: list[str] = []
    for run in runs:
        rep = run.report
        want = run.criterion.expect.tests_min
        if rep is None or run.timed_out or rep.collection_errors or id(run) in early or deps_pending:
            continue
        if rep.collected < want:
            short.append(f"{shlex.join(run.criterion.argv)} {rep.collected}/{want}")
    unrun_files: list[str] = []
    if not stopped and not no_junit and any(rep.format == PYTEST for rep in usable):
        seen = {_case_file(c.id) for rep in usable for c in rep.cases}
        red_files: dict[str, bool] = {}  # failing file this build carries -> holds a listed test
        for r in red_runs:
            if r.report is None:
                continue
            mine = {c.id for tid in listed for c in crit.match_test_ids(tid, r.report)}
            for c in r.report.cases:
                f = _case_file(c.id)
                if c.status in _RED and f in written_set and path_in(f, carried_paths):
                    red_files[f] = red_files.get(f, False) or c.id in mine
        unrun_files = [f for f in sorted(set(red_files) - seen) if not red_files[f]]

    placement: list[str] = []
    if misplaced:
        placement.append(
            f"build 카드 {build_id}의 테스트가 가져오는 모듈이 그 카드의 시작 트리에 없습니다: "
            f"{_ids(_uniq(misplaced))}. 이 카드가 그 모듈을 그 build 카드에 실리지 않는 곳에 썼습니다. "
            "build 카드에는 그 카드의 수락 테스트 경로와 이 카드 자신의 경로의 테스트 아닌 파일만 "
            "실리므로, 테스트가 읽는 도우미는 그곳에 두세요"
        )
    if test_cards:
        placement.append(
            f"build 카드 {build_id}의 테스트가 가져오는 모듈이 이 카드의 경로에 있어야 하는데 없거나 "
            f"그 이름이 없습니다: {_ids(_uniq(test_cards))}. 그 경로에는 이 카드만 쓸 수 있으니, "
            "테스트가 읽는 도우미를 그 이름으로 쓰세요"
        )
    if unloadable:
        placement.append(
            f"build 카드 {build_id}의 시작 트리에 있는 모듈을 이 카드가 쓴 테스트가 불러오지 못합니다: "
            f"{_ids(_uniq(unloadable))}. 테스트가 그 모듈을 어떤 이름과 경로로 가져오는지 보세요"
        )
    if bad_written:
        placement.append(
            f"build 카드 {build_id}의 시작 트리에서 이 카드가 쓴 테스트 파일을 불러오지 못합니다: "
            f"{_ids(sorted(set(bad_written)))}. 그 파일이 읽는 것이 그 build 카드에 실리지 않는 곳에 "
            "있는지 보세요"
        )
    if not_carried:
        placement.append(
            f"build 카드 {build_id}의 수락 테스트가 그 카드에 실리는 파일에 없습니다: {_ids(not_carried)}. "
            f"그 카드의 수락 테스트 경로({', '.join(own_paths)}) 아래로 옮기세요"
        )
    if not_red:
        placement.append(
            f"build 카드 {build_id}의 수락 테스트가 그 카드의 시작 트리에서는 본문에서 실패하지 않습니다"
            f"(통과, 건너뜀, 준비 단계 오류): {_ids(sorted(set(not_red)))}. 그 테스트가 그 build 카드에 "
            "실리지 않는 파일에 기대는지 보세요"
        )
    if unmakeable_other:
        placement.append(
            f"build 카드 {build_id}의 기준이 돌리는 테스트 중 그 카드의 수락 테스트가 아닌 것이 "
            f"그 카드가 만들 수 없는 모듈을 가져옵니다: {_ids(_uniq(unmakeable_other))}. 그 카드가 "
            "통과시킬 수 없는 테스트는 그 경로에 두지 말고, 여러 build 카드에 걸친 테스트는 종단 수락 "
            "카드에 맡기세요"
        )
    if unrun_files:
        placement.append(
            f"build 카드 {build_id}에 실려 main에 함께 올라갈 실패하는 테스트 파일을 그 카드의 기준이 "
            f"돌리지 않고, 그 안에 그 카드의 수락 테스트도 없습니다: {_ids(unrun_files)}. 그 카드의 "
            "수락 테스트가 아닌 테스트는 그 경로에 두지 말고, 여러 build 카드에 걸친 테스트는 종단 수락 "
            "카드에 맡기세요"
        )
    problems: list[str] = []
    if short:
        problems.append(f"{CRITERION_TESTS_MIN_KO}: {'; '.join(short)}")
    if unmakeable_listed:
        problems.append(f"{PREVIEW_UNMAKEABLE_KO}: {_ids(_uniq(unmakeable_listed))}")
    if unrun_listed:
        problems.append(f"{PREVIEW_UNRUN_LISTED_KO}: {_ids(_uniq(unrun_listed))}")
    if bad_main:
        problems.append(f"{PREVIEW_MAIN_COLLECT_KO}: {_ids(sorted(set(bad_main)))}")
    unknown = [
        text
        for text, why in (
            (PREVIEW_STOPPED_KO, expected_stop),
            (PREVIEW_NO_JUNIT_KO, no_junit),
            (PREVIEW_EARLY_STOP_KO, bool(early)),
            (PREVIEW_DEPS_PENDING_KO, deps_pending),
            (f"{PREVIEW_UNKNOWN_MODULE_KO}: {_ids(_uniq(unknown_mods))}", bool(unknown_mods)),
        )
        if why
    ]
    return PreviewOutcome(
        build_id=build_id,
        placement_ko=tuple(placement),
        card_problems_ko=tuple(problems),
        expected_red=tuple(dict.fromkeys(expected)),
        unknown_ko="; ".join(unknown) or None,
        counts=_sum_counts(usable),
    )


def build_preview(
    r2: R2Plan,
    canonical: Canonical,
    *,
    card: Card | CardSpec,
    build_id: str,
    base_tree: str,
    start_tree: str,
    pin: acceptance.Pin,
    full_pin: acceptance.Pin,
    red_runs: Sequence[CommandRun],
    provided: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
    deps_pending: bool = False,
) -> PreviewOutcome:
    """DN-18: a build card's ``done_criteria`` in one R2 job on ``start_tree`` (the base
    with ``pin``, its part of ``full_pin``: ``acceptance.build_start_tree``), after its test
    card's red check passed and before the pin; ``preview_findings`` reads the runs
    (``deps_pending``: see there).

    The runs see the tree the build's acceptance stage would see before any change: the
    start tree with the pinned originals and the base's test config
    (``acceptance_check_tree``). A criterion naming a test path the start tree lacks is
    left to the start check (S15, held before a paid run). R2 problems come back as
    ``infra_error`` / ``timed_out``: the caller checks again, nothing is concluded.
    """
    spec = _spec(card)
    if spec.kind is not CardKind.BUILD or spec.acceptance is None or not spec.done_criteria:
        return PreviewOutcome(build_id=build_id, start_tree=start_tree, unknown_ko=PREVIEW_NO_CRITERIA_KO)
    collect = pytest_collect(canonical, start_tree, criteria=spec.done_criteria)
    unreachable = unreachable_criterion_paths(
        canonical, spec, tree=start_tree, keep=pin.paths, test_globs=collect.globs
    )
    if unreachable:
        return PreviewOutcome(build_id=build_id, start_tree=start_tree, unknown_ko=PREVIEW_UNREACHABLE_KO)
    check_tree = acceptance_check_tree(
        canonical, start_tree, pin_commit=pin.commit, acceptance_paths=pin.paths, base_tree=base_tree
    )
    job = run_job(r2, canonical, tree=check_tree, criteria=spec.done_criteria, job_id=job_id, tmp_dir=tmp_dir)
    if job.infra:
        return PreviewOutcome(
            build_id=build_id,
            start_tree=start_tree,
            infra_error=job.infra_error,
            timed_out=job.timed_out,
            cleanup_error=job.cleanup_error,
        )
    out = preview_findings(
        job.runs,
        build_id=build_id,
        listed=spec.acceptance.test_ids,
        own_paths=spec.acceptance.paths,
        carried_paths=pin.paths,
        start_files=canonical.ls_tree(check_tree),
        pin_files=canonical.ls_tree(full_pin.tree),
        written=changed_files(canonical, base_tree, full_pin.tree, full_pin.paths),
        provided=provided,
        red_runs=red_runs,
        test_paths=full_pin.paths,
        config_stops_early=collect.stops_early,
        deps_pending=deps_pending,
    )
    return replace(out, start_tree=start_tree, cleanup_error=job.cleanup_error)


# ---------------------------------------------------------------------------
# §8.1 item 4: full tests against the base, §5 flaky tests


@dataclass(frozen=True, kw_only=True)
class Baseline:
    """Cached full-test results of one base tree (``baseline_cache`` values)."""

    report: JUnitReport
    #: The three extra base runs of §5, made the first time a candidate needed them.
    reruns: tuple[JUnitReport, ...] | None = None


@dataclass(frozen=True, kw_only=True)
class FullTestOutcome:
    ok: bool
    skipped: bool = False
    note_ko: str | None = None
    reasons_ko: tuple[str, ...] = ()
    junit_problems_ko: tuple[str, ...] = ()
    #: Base-passing tests the candidate breaks (decided ``task_fail``).
    regressions: tuple[str, ...] = ()
    #: Old tests that are flaky on the base too (§5): quarantine them, not a task failure.
    flaky: tuple[str, ...] = ()
    base_counts: Mapping[str, int] = field(default_factory=dict)
    cand_counts: Mapping[str, int] = field(default_factory=dict)
    jobs: int = 0  # R2 jobs this call started
    infra_error: str | None = None
    timed_out: bool = False
    #: (test id, message) of failing candidate tests. Worker-written: handoff only, never the judge.
    test_output: tuple[tuple[str, str], ...] = ()
    #: Cleanup problems of the R2 jobs this call ran (Korean). Results stay valid.
    cleanup_errors: tuple[str, ...] = ()

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out


_RED = (CaseStatus.FAILED, CaseStatus.ERROR)


def _status(report: JUnitReport | None, tid: str) -> CaseStatus | None:
    if report is None:
        return None
    case = report.by_id.get(tid)
    return case.status if case is not None else None


def _broken(base: JUnitReport, cand: JUnitReport) -> list[str]:
    """Ids passing on the base that do not pass (or are missing) on the candidate."""
    return sorted(
        c.id
        for c in base.cases
        if c.status is CaseStatus.PASSED and _status(cand, c.id) is not CaseStatus.PASSED
    )


def is_acceptance_test(tid: str, acceptance_test_ids: Iterable[str], acceptance_paths: Iterable[str]) -> bool:
    """The card's own acceptance test (§5: never flaky): by id (as criteria matches) or by file."""
    stripped = _strip_params(tid)
    for a in acceptance_test_ids:
        a = a.strip()
        if a and any(t == a or t.endswith("::" + a) for t in (tid, stripped)):
            return True
    file = tid.split("::", 1)[0]
    return prot.matches_any(file, tuple(acceptance_paths), casefold=True)


def _failing_messages(report: JUnitReport | None, only: Iterable[str] | None = None) -> list[tuple[str, str]]:
    if report is None:
        return []
    wanted = set(only) if only is not None else None
    out = []
    for c in report.cases:
        if c.status in (CaseStatus.FAILED, CaseStatus.ERROR) and (wanted is None or c.id in wanted):
            out.append((c.id, c.message[:_MESSAGE_CHARS]))
    return out[:_MAX_TEST_OUTPUT]


def full_test_stage(
    r2: R2Plan,
    canonical: Canonical,
    *,
    base_tree: str,
    candidate_tree: str,
    full_test: DoneCriterion | None,
    baseline_cache: MutableMapping[object, Baseline],
    acceptance_test_ids: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
    acceptance_paths: Sequence[str] = (),
) -> FullTestOutcome:
    """§8.1 item 4 and the flaky rule of §5.

    Runs ``full_test`` on ``base_tree`` (cached in ``baseline_cache`` under
    ``(base tree id, full_test)``; a plain dict is fine, concurrent misses only
    run the base twice) and on ``candidate_tree`` (the acceptance check tree).
    ``criteria.compare_with_baseline`` decides; its ``expect`` is not used.
    Collection errors and skip/xfail/deselect growth fail at once. Base-passing
    tests that fail on the candidate are re-run: the whole command twice more
    on the candidate and three more times on the base (each run a fresh R2
    job, P1a-DEFAULT: the whole command, not just the failing ids, so it works
    for every runner), then ``criteria.flaky_decision`` per test with the
    first base run counted too (four base runs). The card's acceptance tests
    and tests passing every base run are never flaky. ``full_test`` None:
    skipped with a note (the manager passes the repo's command).

    ``acceptance_paths`` (the card's pin paths): a file under them that the
    candidate adds, changes or removes against the base is a pinned acceptance
    file the card brings to main. Any failing case, load error, or base-passing
    test not passing there makes the outcome a card problem (``infra_error``
    starting with ``PINNED_TEST_RED_KO``), before any other comparison and with no
    re-runs (§5: acceptance tests are never flaky): the card's criteria passed, so
    the rest of its pinned tests is what keeps main from going red (§14).

    Job ids are ``<job_id>-fb``/``-fc`` and ``-fb1..3``/``-fc1..2``. Cleanup
    problems of those jobs are kept in ``cleanup_errors``.
    """
    if full_test is None:
        return FullTestOutcome(ok=True, skipped=True, note_ko=NO_FULL_TEST_NOTE_KO)
    cleanups: list[str] = []
    pinned = changed_files(canonical, base_tree, candidate_tree, acceptance_paths)
    out = _full_test(
        r2,
        canonical,
        base_tree=base_tree,
        candidate_tree=candidate_tree,
        full_test=full_test,
        baseline_cache=baseline_cache,
        acceptance_test_ids=acceptance_test_ids,
        job_id=job_id,
        tmp_dir=tmp_dir,
        acceptance_paths=acceptance_paths,
        pinned=pinned,
        cleanups=cleanups,
    )
    return replace(out, cleanup_errors=tuple(cleanups)) if cleanups else out


def _pinned_failures(base: JUnitReport, cand: JUnitReport, pinned: frozenset[str]) -> list[str]:
    """Ids in ``pinned`` files (U0/U1/U7) that fail, cannot load, or passed on the base and
    do not pass now (removed, renamed or skipped by the test card)."""
    if not pinned:
        return []
    bad = {c.id for c in cand.cases if c.status in _RED and _case_file(c.id) in pinned}
    bad |= {e for e in cand.collection_errors if _case_file(e) in pinned}
    bad |= {
        c.id
        for c in base.cases
        if c.status is CaseStatus.PASSED
        and _case_file(c.id) in pinned
        and _status(cand, c.id) is not CaseStatus.PASSED
    }
    return sorted(bad)


def _full_test(
    r2: R2Plan,
    canonical: Canonical,
    *,
    base_tree: str,
    candidate_tree: str,
    full_test: DoneCriterion,
    baseline_cache: MutableMapping[object, Baseline],
    acceptance_test_ids: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
    acceptance_paths: Sequence[str],
    pinned: frozenset[str],
    cleanups: list[str],
) -> FullTestOutcome:
    key = (canonical.tree_of(base_tree), full_test)
    jobs = 0

    def one(tree: str, suffix: str) -> JobRuns:
        nonlocal jobs
        jobs += 1
        j = run_job(
            r2,
            canonical,
            tree=tree,
            criteria=(full_test,),
            job_id=f"{job_id}-{suffix}",
            tmp_dir=tmp_dir,
            check_output=not suffix.startswith("fb"),  # fb, fb1..3: the base tree
        )
        if j.cleanup_error:
            cleanups.append(f"{j.job_id}: {j.cleanup_error}")
        return j

    def infra(j: JobRuns, base_counts: Mapping[str, int] | None = None) -> FullTestOutcome:
        return FullTestOutcome(
            ok=False,
            infra_error=j.infra_error,
            timed_out=j.timed_out,
            jobs=jobs,
            base_counts=dict(base_counts or {}),
        )

    def base_missing(j: JobRuns) -> FullTestOutcome:
        why = j.runs[0].junit_problem_ko if j.runs else None
        return FullTestOutcome(
            ok=False,
            infra_error="기준 SHA에서 전체 테스트 결과를 얻지 못했습니다" + (f" ({why})" if why else ""),
            jobs=jobs,
        )

    baseline = baseline_cache.get(key)
    if baseline is None:
        j = one(base_tree, "fb")
        if j.infra:
            return infra(j)
        if j.runs[0].report is None:
            # P1a-DEFAULT: the base's own suite giving no JUnit is not the candidate's fault.
            return base_missing(j)
        baseline = Baseline(report=j.runs[0].report)
        baseline_cache[key] = baseline
    base = baseline.report
    base_counts = base.counts()

    j = one(candidate_tree, "fc")
    if j.infra:
        return infra(j, base_counts)
    cand = j.runs[0].report
    if cand is None:
        return FullTestOutcome(
            ok=False,
            reasons_ko=("후보에서 전체 테스트 결과(JUnit)를 얻지 못했습니다",),
            junit_problems_ko=_junit_problems(j.runs),
            base_counts=base_counts,
            jobs=jobs,
        )
    cand_counts = cand.counts()
    red_pinned = _pinned_failures(base, cand, pinned)
    if red_pinned:
        return FullTestOutcome(
            ok=False,
            infra_error=f"{PINNED_TEST_RED_KO}: {_ids(red_pinned)}",
            base_counts=base_counts,
            cand_counts=cand_counts,
            jobs=jobs,
            test_output=tuple(_failing_messages(cand, red_pinned)),
        )
    broken = _broken(base, cand)
    # Everything except the broken tests (collection errors, skip growth) fails without re-runs.
    broken_set = set(broken)
    rest = replace(base, cases=tuple(c for c in base.cases if c.id not in broken_set))
    other = crit.compare_with_baseline(rest, cand)
    if other:
        return FullTestOutcome(
            ok=False,
            reasons_ko=tuple(crit.compare_with_baseline(base, cand)),
            regressions=tuple(broken),
            base_counts=base_counts,
            cand_counts=cand_counts,
            jobs=jobs,
            test_output=tuple(_failing_messages(cand, broken)),
        )
    if not broken:
        return FullTestOutcome(ok=True, base_counts=base_counts, cand_counts=cand_counts, jobs=jobs)

    cand_runs: list[JUnitReport | None] = [cand]
    for n in range(1, CAND_RERUNS + 1):
        j = one(candidate_tree, f"fc{n}")
        if j.infra:
            return infra(j, base_counts)
        cand_runs.append(j.runs[0].report)  # None: every test counts as not passing
    if baseline.reruns is None:
        reruns: list[JUnitReport] = []
        for n in range(1, BASE_RERUNS + 1):
            j = one(base_tree, f"fb{n}")
            if j.infra:
                return infra(j, base_counts)
            if j.runs[0].report is None:
                return base_missing(j)
            reruns.append(j.runs[0].report)
        baseline = replace(baseline, reruns=tuple(reruns))
        baseline_cache[key] = baseline
    base_runs: list[JUnitReport] = [base, *(baseline.reruns or ())]

    regress: list[str] = []
    flaky: list[str] = []
    for tid in broken:
        decision = crit.flaky_decision(
            tid,
            is_acceptance=is_acceptance_test(tid, acceptance_test_ids, acceptance_paths),
            base_runs=[_status(r, tid) for r in base_runs],
            cand_runs=[_status(r, tid) for r in cand_runs],
        )
        if decision == "task_fail":
            regress.append(tid)
        elif decision == "flaky":
            flaky.append(tid)
    reasons: list[str] = []
    if regress:
        reasons.append(
            f"기준 SHA에서 통과하던 테스트가 후보에서 다시 돌려도 통과하지 못합니다: {_ids(regress)}"
        )
    return FullTestOutcome(
        ok=not regress,
        reasons_ko=tuple(reasons),
        regressions=tuple(regress),
        flaky=tuple(flaky),
        base_counts=base_counts,
        cand_counts=cand_counts,
        jobs=jobs,
        test_output=tuple(_failing_messages(cand, regress)),
    )


def _ids(ids: Sequence[str], limit: int = 5) -> str:
    shown = ", ".join(ids[:limit])
    return shown + (f" 외 {len(ids) - limit}개" if len(ids) > limit else "")


# ---------------------------------------------------------------------------
# run_checks: the whole §8.1 chain


@dataclass(frozen=True, kw_only=True)
class Failure:
    """One reason a stage failed. ``detail_ko`` is manager-written text (with paths and test ids)."""

    stage: Stage
    code: str
    detail_ko: str
    path: str | None = None
    line: int | None = None


#: Failure codes whose detail may quote worker-writable output; the judge summary masks them.
JUNIT_CODE = "junit"
_MASKED_FOR_JUDGE = {JUNIT_CODE: "JUnit 결과를 읽지 못했습니다"}


def _junit_failures(stage: Stage, problems: Iterable[str]) -> list[Failure]:
    return [Failure(stage=stage, code=JUNIT_CODE, detail_ko=p) for p in problems]


@dataclass(frozen=True, kw_only=True)
class CheckReport:
    """Result of ``run_checks`` (§8.1) for one candidate tree."""

    ok: bool
    #: First failing stage, or ``Stage.DONE`` when every stage passed.
    stage: Stage
    kind: CardKind
    failures: tuple[Failure, ...] = ()
    counts: Mapping[str, int] = field(default_factory=dict)
    #: R2 backend failure (Korean). Not a task failure (§5 transient).
    infra_error: str | None = None
    #: An R2 job ran past its time limit. P1a-DEFAULT: not a task failure (§5 timeout_infra).
    timed_out: bool = False
    #: Old tests found flaky on the base (§5): the manager quarantines them.
    flaky: tuple[str, ...] = ()
    notes_ko: tuple[str, ...] = ()
    #: The tree the R2 stages ran on (the acceptance check tree, or the red-check tree).
    check_tree: str | None = None
    nonexec: NonExecResult | None = None
    red: RedOutcome | None = None
    acceptance: CriteriaOutcome | None = None
    full: FullTestOutcome | None = None
    #: (test id, message) of failing tests. The message is worker-written: handoff only.
    test_output: tuple[tuple[str, str], ...] = ()
    #: R2 containers or remote temp dirs that could not be removed ("<job id>: <reason>",
    #: Korean). The results stay valid; the manager reports these (§11.3), they never fail a card.
    cleanup_errors: tuple[str, ...] = ()
    #: Test files the build card added, left out of items 3-4 (``without_new_test_files``).
    unrun_new_tests: tuple[str, ...] = ()

    @property
    def infra(self) -> bool:
        return self.infra_error is not None or self.timed_out

    @property
    def card_problem(self) -> bool:
        """The card, not the work, is at fault (``CARD_PROBLEM_PREFIXES``): hold it at once."""
        return self.infra_error is not None and self.infra_error.startswith(CARD_PROBLEM_PREFIXES)

    @property
    def outcome(self) -> Outcome | None:
        """§5 class of a failed check: None when ok."""
        if self.ok:
            return None
        if self.timed_out:
            return Outcome.TIMEOUT_INFRA
        if self.infra_error is not None:
            return Outcome.TRANSIENT
        return Outcome.TASK_FAIL

    def handoff_ko(self) -> str:
        """What failed, for the next worker's handoff (§10). Korean, plain."""
        lines: list[str] = []
        if self.ok:
            lines.append("결정적 검사를 모두 통과했습니다.")
        elif self.infra:
            stage = STAGE_KO[self.stage]
            lines.append(f"{stage} 단계를 실행 장소 문제로 끝내지 못했습니다. 작업 실패로 세지 않습니다.")
        else:
            lines.append(f"{STAGE_KO[self.stage]} 단계에서 떨어졌습니다.")
        for f in self.failures:
            where = f.path + (f":{f.line}" if f.line else "") if f.path else ""
            lines.append(f"- {where + ': ' if where else ''}{f.detail_ko}")
        if E2E_RED_BASE_NOTE_KO in self.notes_ko and self.stage is Stage.RED_CHECK:
            lines.append(f"- {E2E_RED_BASE_NOTE_KO}")
        if self.flaky:
            lines.append(f"- 기준에서도 결과가 엇갈리는 기존 테스트(격리): {_ids(list(self.flaky))}")
        if self.unrun_new_tests:
            lines.append(f"- {UNRUN_NEW_TESTS_KO}: {_ids(list(self.unrun_new_tests))}")
        if self.test_output:
            lines.append("실패한 테스트의 출력 (테스트 코드가 쓴 내용):")
            for tid, msg in self.test_output:
                lines.append(f"- {_clean(tid, 200)}: {_clean(msg, _MESSAGE_CHARS)}")
        return "\n".join(lines)

    def proved_rules(self) -> tuple[str, ...]:
        """DN-25: the rules the deterministic checks proved on this change (Korean names),
        so the judge does not spend its reads on them. Only stages that ran and passed."""
        out: list[str] = []
        ne = self.nonexec
        if ne is not None and ne.ok:
            out.append("owns_paths 범위")
            # Plan cards may change protected, hijack and test-config files (§9.3): for them
            # the checks prove only the control files (see ``plan_sensitive_paths``).
            out.append("제어 파일 그대로" if self.kind is CardKind.PLAN else "제어·보호 파일 그대로")
            if self.kind is not CardKind.PLAN:
                out.append("임포트 가로채기 파일 없음")
            out.append("심볼릭 링크·하위 모듈 없음")
            if self.kind in (CardKind.BUILD, CardKind.CHORE):
                out.append("수락 테스트 경로 그대로")
            if self.kind is CardKind.BUILD:
                out.append("테스트 파일 추가·수정 없음")
            out.append("알려진 형식의 비밀값 없음")
        ran_past_pin = self.acceptance is not None or self.full is not None
        if self.kind in (CardKind.BUILD, CardKind.TEST) and ran_past_pin:
            out.append("수락 테스트 고정 해시 일치")
        if self.acceptance is not None and self.acceptance.ok and not self.acceptance.infra:
            out.append("수락 기준 통과")
        full = self.full
        if full is not None and full.ok and not full.skipped and not full.infra:
            out.append("기준에서 통과하던 테스트 그대로 통과, 건너뜀 늘지 않음")
        return tuple(out)

    def plan_sensitive_paths(self) -> tuple[str, ...]:
        """DN-25: protected, import-hijack and test-config paths a plan card changed.

        Plan cards may change them (§9.3), so the checks proved nothing about them: the
        judge is shown them to review on purpose. Empty for other kinds (their checks
        refuse such changes).
        """
        ne = self.nonexec
        if self.kind is not CardKind.PLAN or ne is None:
            return ()
        hits = {
            c.path
            for c in ne.changes
            if prot.is_protected(c.path) is not None
            or prot.is_import_hijack(c.path, shadow=c.status != "D")
            or prot.is_pyproject(c.path)
            or prot.is_package_json(c.path)
        }
        return tuple(sorted(hits))

    def summary_for_judge(self) -> str:
        """Short deterministic summary for the judge (§8.2 "결정적 검사 결과 요약").

        Built only from manager-known facts: stage results, counts, failure
        codes with their manager-written text, file paths and test ids. No
        test output, log or other worker-written text.
        """
        c = self.counts
        if self.ok:
            head = "결정적 검사(§8.1): 통과"
        elif self.infra:
            head = f"결정적 검사(§8.1): {STAGE_KO[self.stage]} 단계를 실행 장소 문제로 끝내지 못함"
        else:
            head = f"결정적 검사(§8.1): 실패 ({STAGE_KO[self.stage]} 단계)"
        lines = [head]
        if self.nonexec is not None:
            state = "통과" if self.nonexec.ok else "실패"
            lines.append(
                f"- 비실행 검사(경로·보호 파일·정적 검사): {state}, 변경 파일 {c.get('changed_files', 0)}개 "
                f"(+{c.get('added_lines', 0)} -{c.get('deleted_lines', 0)}줄, "
                f"바이너리 {c.get('binary_files', 0)}개)"
            )
        if self.red is not None and not self.red.infra:
            state = "통과" if self.red.ok else "실패"
            lines.append(
                f"- red 확인(§3.2 6번): {state}, 수집 {c.get('red_collected', 0)}개 중 "
                f"실패 {c.get('red_failed', 0)}개, 통과 {c.get('red_passed', 0)}개"
            )
            if E2E_RED_BASE_NOTE_KO in self.notes_ko:
                lines.append(f"  {E2E_RED_BASE_NOTE_KO}")
        if self.acceptance is not None and not self.acceptance.infra:
            state = "통과" if self.acceptance.ok else "실패"
            lines.append(
                f"- 수락 기준(§8.1 3번): {state}, 기준 {len(self.acceptance.runs)}개, "
                f"실행 {c.get('acceptance_ran', 0)}개 중 통과 {c.get('acceptance_passed', 0)}개, "
                f"실패 {c.get('acceptance_failed', 0)}개, 건너뜀 {c.get('acceptance_skipped', 0)}개"
            )
        if self.full is not None and not self.full.infra:
            if self.full.skipped:
                lines.append("- 전체 테스트(§8.1 4번): 건너뜀 (명령 없음)")
            else:
                state = "통과" if self.full.ok else "실패"
                lines.append(
                    f"- 전체 테스트(§8.1 4번): {state}, 기준 통과 {c.get('full_base_passed', 0)}개 → "
                    f"후보 통과 {c.get('full_cand_passed', 0)}개, 실행 {c.get('full_jobs', 0)}회"
                )
                if self.full.regressions:
                    lines.append(f"  통과하지 못한 기존 테스트: {_ids(list(self.full.regressions), 10)}")
                if self.full.flaky:
                    lines.append(f"  기준에서도 엇갈려 격리한 테스트: {_ids(list(self.full.flaky), 10)}")
        if COVERAGE_NOTE_KO in self.notes_ko:
            lines.append(f"- {COVERAGE_NOTE_KO}")
        if self.unrun_new_tests:
            lines.append(f"- {UNRUN_NEW_TESTS_KO}: {_ids(list(self.unrun_new_tests))}")
        proved = self.proved_rules()
        if proved:
            lines.append(f"- {PROVED_KO}: {', '.join(proved)}")
        sensitive = self.plan_sensitive_paths()
        if sensitive:
            lines.append(f"- {PLAN_SENSITIVE_KO}: {_ids(list(sensitive), 10)}")
        if self.failures:
            lines.append("실패 항목:")
            for f in self.failures[:_SUMMARY_FAILURES]:
                where = f.path + (f":{f.line}" if f.line else "") if f.path else ""
                detail = _MASKED_FOR_JUDGE.get(f.code, f.detail_ko)
                lines.append(f"- [{f.code}] {where + ' ' if where else ''}{detail}")
            if len(self.failures) > _SUMMARY_FAILURES:
                lines.append(f"- 외 {len(self.failures) - _SUMMARY_FAILURES}개")
        return "\n".join(_clean(line, _SUMMARY_LINE_CHARS) for line in lines)


_DROP = frozenset({"Cc", "Cf", "Cs", "Co", "Zl", "Zp"})
_SPACES = re.compile(r"\s+")


def _clean(text: str, limit: int) -> str:
    """One line: NFKC, no control/format/bidi characters, no tag look-alikes, secrets masked, capped."""
    text = unicodedata.normalize("NFKC", _SPACES.sub(" ", text))
    text = "".join(ch for ch in text if unicodedata.category(ch) not in _DROP)
    text = redact.redact(text).replace("<", "‹").replace(">", "›")
    return text if len(text) <= limit else text[: limit - 1] + "…"


def _counts(
    ne: NonExecResult | None,
    red: RedOutcome | None,
    acc: CriteriaOutcome | None,
    full: FullTestOutcome | None,
) -> dict[str, int]:
    out: dict[str, int] = {}
    if ne is not None:
        out |= {
            "changed_files": len({ch.path for ch in ne.changes}),
            "added_lines": ne.added_lines,
            "deleted_lines": ne.deleted_lines,
            "binary_files": ne.binary_files,
        }
    if red is not None:
        rc = red.counts()
        out |= {
            "red_collected": rc.get("collected", 0),
            "red_failed": rc.get("failed", 0) + rc.get("errors", 0),
            "red_passed": rc.get("passed", 0),
        }
    if acc is not None:
        ac = acc.counts()
        out |= {
            "acceptance_ran": ac.get("ran", 0),
            "acceptance_passed": ac.get("passed", 0),
            "acceptance_failed": ac.get("failed", 0) + ac.get("errors", 0),
            "acceptance_skipped": ac.get("skipped", 0) + ac.get("deselected", 0),
        }
    if full is not None and not full.skipped:
        out |= {
            "full_base_passed": full.base_counts.get("passed", 0),
            "full_cand_passed": full.cand_counts.get("passed", 0),
            "full_jobs": full.jobs,
            "flaky": len(full.flaky),
        }
    return out


def nonexec_only(
    canonical: Canonical,
    *,
    card: Card | CardSpec,
    from_tree: str,
    candidate_tree: str,
    acceptance_paths: Sequence[str] = (),
    goal_test_ids: Sequence[str] = (),
    full_test: DoneCriterion | None = None,
) -> CheckReport | None:
    """§8.1 items 1-2 alone, the way ``run_checks`` runs them, for an attempt whose R2
    place is not ready yet (DN-19): a failure is applied at once (no R2 needed), a pass
    proves nothing about items 3-4 and gives None (the full checks run once R2 is ready).
    Runs no repository code; the built-in shadow lists only (a measured list only adds)."""
    spec = _spec(card)
    collect = pytest_collect(
        canonical, from_tree, criteria=(*spec.done_criteria, *((full_test,) if full_test else ()))
    )
    ne = nonexec_stage(
        canonical,
        card=spec,
        from_tree=from_tree,
        to_tree=candidate_tree,
        acceptance_paths=acceptance_paths,
        build_diff=True,
        test_ids=goal_test_ids,
        collect=collect,
    )
    if ne.ok:
        return None
    fails = tuple(
        Failure(stage=Stage.NONEXEC, code=f.code, detail_ko=f.detail_ko, path=f.path, line=f.line)
        for f in ne.failures
    )
    return CheckReport(
        ok=False,
        stage=Stage.NONEXEC,
        kind=spec.kind,
        failures=fails,
        counts=_counts(ne, None, None, None),
        nonexec=ne,
    )


def run_checks(
    canonical: Canonical,
    *,
    card: Card | CardSpec,
    r2: R2Plan,
    base_tree: str,
    from_tree: str,
    candidate_tree: str,
    acceptance_paths: Sequence[str],
    job_id: str,
    tmp_dir: Path | str,
    baseline_cache: MutableMapping[object, Baseline],
    pin: acceptance.Pin | None = None,
    goal_test_ids: Sequence[str] = (),
    required_test_ids: Sequence[str] | None = None,
    full_test: DoneCriterion | None = None,
    phase: Phase = "attempt",
    build_tests: Sequence[BuildTests] = (),
    red_base_tree: str | None = None,
    lock_held: bool = False,
) -> CheckReport:
    """Every deterministic check of §8.1 on one candidate tree; stops at the first failing stage.

    Arguments:

    - ``base_tree``: the main tree the change is measured against (the
      attempt's base commit, or current main for a merge candidate). Full
      tests run on it; the protected test config comes from it.
    - ``from_tree``: the tree the change starts from. Attempt: the attempt's
      start tree (base + pin overlay, §3.1). Merge (§9.1 item 2): main + the
      pin overlay (``acceptance.build_start_tree``), so the diff is the build
      change only; the pinned files in the candidate are checked by hash.
    - ``candidate_tree``: the collected result tree, or the merge candidate.
    - ``acceptance_paths`` / ``goal_test_ids``: every acceptance glob and test
      id of the goal (nonexec and static rules).
    - ``pin``: the card's acceptance pin; required for build cards and for a
      test card at ``phase="merge"`` (the end-to-end card, merged alone).
    - ``required_test_ids``: default the card's ``acceptance.test_ids``. For a
      test card before its pin, pass every id the build cards expect of it.
    - ``full_test``: the repo's full test command (None: skipped with a note).
    - ``phase``: only changes test cards: ``attempt`` runs the red check
      (§3.2 item 6) instead of items 3-4; ``merge`` requires them to pass.
    - ``build_tests``: a test card's build cards for the red check's placement
      rule (``placement_problems``).
    - ``red_base_tree``: the tree the red check measures against in place of
      ``base_tree`` (P1a-DEFAULT, §3.2 item 6): the end-to-end card's attempt
      base with the goal's build work undone (``repos.e2e_red_base``); the report then carries
      ``E2E_RED_BASE_NOTE_KO`` for the judge and the next worker. Only read for
      a test card at ``phase="attempt"``.
    - ``job_id``: prefix of every R2 job id (``-red``, ``-acc``, ``-fb``,
      ``-fc``...); unique among concurrent checks (the attempt id), at most
      55 characters.

    Stage order: for a build card, first its criteria against the start tree
    (``unreachable_criterion_paths``: a card problem, reported as
    ``infra_error`` so it is not a strike); nonexec (items 1-2; nothing runs
    when it fails), then for a
    test card at attempt the red check; otherwise the pinned-hash check on
    the candidate, the acceptance criteria on the acceptance check tree
    (item 3; plan cards keep their own test config), the full tests (item 4),
    coverage (item 5) noted as not in P1a.

    Raises ``ValueError`` when a build card comes without its pin or with a
    ``from_tree`` that does not carry it, and lets ``gitops.GitError`` /
    ``RepoLockTimeout`` through (manager-side problems).
    """
    spec = _spec(card)
    notes: list[str] = []
    dropped_tests: tuple[str, ...] = ()
    accept_ids = tuple(spec.acceptance.test_ids) if spec.acceptance is not None else ()
    required = tuple(required_test_ids) if required_test_ids is not None else accept_ids

    def report(
        *,
        ok: bool,
        stage: Stage,
        failures: Iterable[Failure] = (),
        ne: NonExecResult | None = None,
        red: RedOutcome | None = None,
        acc: CriteriaOutcome | None = None,
        full: FullTestOutcome | None = None,
        tree: str | None = None,
        infra_error: str | None = None,
        timed_out: bool = False,
        output: Iterable[tuple[str, str]] = (),
    ) -> CheckReport:
        cleanups: list[str] = []
        if red is not None and red.cleanup_error:
            cleanups.append(f"{job_id}-red: {red.cleanup_error}")
        if acc is not None and acc.cleanup_error:
            cleanups.append(f"{job_id}-acc: {acc.cleanup_error}")
        if full is not None:
            cleanups += full.cleanup_errors
        return CheckReport(
            ok=ok,
            stage=stage,
            kind=spec.kind,
            failures=tuple(failures),
            cleanup_errors=tuple(cleanups),
            counts=_counts(ne, red, acc, full),
            infra_error=infra_error,
            timed_out=timed_out,
            flaky=full.flaky if full is not None else (),
            notes_ko=tuple(notes),
            check_tree=tree,
            nonexec=ne,
            red=red,
            acceptance=acc,
            full=full,
            test_output=tuple((tid, msg) for tid, msg in output)[:_MAX_TEST_OUTPUT],
            unrun_new_tests=dropped_tests,
        )

    if spec.kind is CardKind.BUILD:
        if pin is None:
            raise ValueError("a build card needs its acceptance pin")
        # A from_tree without the pinned files would make them look like build changes and
        # fail the card for the caller's mistake (a false strike), so refuse it outright.
        if acceptance.verify_hashes(canonical, from_tree, pin.file_hashes, acceptance_paths=pin.paths):
            raise ValueError("from_tree must carry the pin: use acceptance.build_start_tree")
    collect = pytest_collect(
        canonical, from_tree, criteria=(*spec.done_criteria, *((full_test,) if full_test else ()))
    )
    if spec.kind is CardKind.BUILD and pin is not None:
        missing = unreachable_criterion_paths(
            canonical, spec, tree=from_tree, keep=pin.paths, test_globs=collect.globs
        )
        if missing:
            # The card, not the work, is wrong: not a strike. P1a-DEFAULT: reported as a
            # check-place problem; the manager holds the card at once with this text.
            return report(
                ok=False,
                stage=Stage.ACCEPTANCE,
                infra_error=f"{CRITERION_TEST_PATH_KO}: {_ids(missing)}",
            )

    # §8.1 items 1-2. Nothing the worker wrote runs before these pass.
    ne = nonexec_stage(
        canonical,
        card=spec,
        from_tree=from_tree,
        to_tree=candidate_tree,
        acceptance_paths=acceptance_paths,
        build_diff=True,
        test_ids=goal_test_ids,
        collect=collect,
        shadow_names=r2.shadow_names,
    )
    if not ne.ok:
        fails = [
            Failure(stage=Stage.NONEXEC, code=f.code, detail_ko=f.detail_ko, path=f.path, line=f.line)
            for f in ne.failures
        ]
        return report(ok=False, stage=Stage.NONEXEC, failures=fails, ne=ne)

    # §3.2 item 6: a test card before its pin.
    if spec.kind is CardKind.TEST and phase == "attempt":
        if red_base_tree is not None:
            notes.append(E2E_RED_BASE_NOTE_KO)
        red = red_check_stage(
            r2,
            canonical,
            base_tree=red_base_tree if red_base_tree is not None else base_tree,
            test_result_tree=candidate_tree,
            card=spec,
            required_test_ids=required,
            job_id=f"{job_id}-red",
            tmp_dir=tmp_dir,
            build_tests=build_tests,
            full_test=full_test,
            baseline_cache=baseline_cache,
            lock_held=lock_held,
        )
        if red.infra:
            return report(
                ok=False,
                stage=Stage.RED_CHECK,
                ne=ne,
                red=red,
                tree=red.tree,
                infra_error=red.infra_error,
                timed_out=red.timed_out,
            )
        fails = [Failure(stage=Stage.RED_CHECK, code="red_check", detail_ko=r) for r in red.reasons_ko]
        fails += _junit_failures(Stage.RED_CHECK, red.junit_problems_ko)
        passing = [
            (c.id, "구현 전인데 통과했습니다")
            for run in red.runs
            if run.report
            for c in run.report.cases
            if c.status is CaseStatus.PASSED
        ]
        return report(
            ok=red.ok,
            stage=Stage.DONE if red.ok else Stage.RED_CHECK,
            failures=fails,
            ne=ne,
            red=red,
            tree=red.tree,
            output=passing,
        )

    if pin is None and (spec.kind is CardKind.BUILD or spec.kind is CardKind.TEST):
        raise ValueError(f"{spec.kind.value} card needs its acceptance pin for phase {phase!r}")

    # §8.1 item 3: the candidate must carry the pinned files unchanged, then the criteria run
    # on the candidate with the pinned originals and the base's test config laid over it.
    if pin is not None:
        problems = acceptance.verify_hashes(
            canonical, candidate_tree, pin.file_hashes, acceptance_paths=pin.paths
        )
        if problems:
            fails = [
                Failure(stage=Stage.ACCEPTANCE, code="acceptance_weakened", detail_ko=p) for p in problems
            ]
            return report(ok=False, stage=Stage.ACCEPTANCE, failures=fails, ne=ne)
    if spec.kind is CardKind.PLAN:
        # P1a-DEFAULT: plan cards are the ones allowed to change test config (§9.3); keep theirs.
        check_tree = canonical.tree_of(candidate_tree)
    else:
        check_tree = acceptance_check_tree(
            canonical,
            candidate_tree,
            pin_commit=pin.commit if pin is not None else None,
            acceptance_paths=pin.paths if pin is not None else (),
            base_tree=base_tree,
            lock_held=lock_held,
        )
    if spec.kind is CardKind.BUILD and pin is not None:
        check_tree, dropped_tests = without_new_test_files(
            canonical,
            check_tree,
            base_tree=base_tree,
            keep=pin.paths,
            extra_test_globs=collect.test_globs,
            doctest_globs=collect.doctest_globs,
            test_roots=collect.test_roots,
            lock_held=lock_held,
        )
    if pin is not None:
        problems = acceptance.verify_hashes(
            canonical, check_tree, pin.file_hashes, acceptance_paths=pin.paths
        )
        if problems:
            # The candidate matched but the pin's own tree does not: the pin is broken, not the work.
            return report(
                ok=False,
                stage=Stage.ACCEPTANCE,
                ne=ne,
                tree=check_tree,
                infra_error=f"고정된 수락 테스트가 기록과 다릅니다: {problems[0]}",
            )

    acc: CriteriaOutcome | None = None
    if spec.done_criteria:
        acc = run_criteria(
            r2,
            canonical,
            tree=check_tree,
            criteria=spec.done_criteria,
            required_test_ids=required,
            job_id=f"{job_id}-acc",
            tmp_dir=tmp_dir,
        )
        if acc.infra:
            return report(
                ok=False,
                stage=Stage.ACCEPTANCE,
                ne=ne,
                acc=acc,
                tree=check_tree,
                infra_error=acc.infra_error,
                timed_out=acc.timed_out,
            )
        short = tests_min_shortfall(acc, required) if spec.kind is CardKind.BUILD else None
        if short is not None:
            # The card asks for more tests than a build can run (T14): a card problem, not a
            # strike; the manager holds the card at once with this text.
            return report(
                ok=False,
                stage=Stage.ACCEPTANCE,
                ne=ne,
                acc=acc,
                tree=check_tree,
                infra_error=f"{CRITERION_TESTS_MIN_KO}: {short}",
            )
        if not acc.ok:
            fails = [Failure(stage=Stage.ACCEPTANCE, code="criteria", detail_ko=r) for r in acc.reasons_ko]
            fails += _junit_failures(Stage.ACCEPTANCE, acc.junit_problems_ko)
            output = [m for run in acc.runs for m in _failing_messages(run.report)]
            return report(
                ok=False,
                stage=Stage.ACCEPTANCE,
                failures=fails,
                ne=ne,
                acc=acc,
                tree=check_tree,
                output=output,
            )
    else:
        notes.append(NO_CRITERIA_NOTE_KO)

    # §8.1 item 4.
    full = full_test_stage(
        r2,
        canonical,
        base_tree=base_tree,
        candidate_tree=check_tree,
        full_test=full_test,
        baseline_cache=baseline_cache,
        acceptance_test_ids=required,
        acceptance_paths=pin.paths if pin is not None else (),
        job_id=job_id,
        tmp_dir=tmp_dir,
    )
    if full.skipped and full.note_ko:
        notes.append(full.note_ko)
    if full.infra:
        return report(
            ok=False,
            stage=Stage.FULL_TEST,
            ne=ne,
            acc=acc,
            full=full,
            tree=check_tree,
            infra_error=full.infra_error,
            timed_out=full.timed_out,
        )
    if not full.ok:
        code = "regression" if full.regressions else "full_test"
        fails = [Failure(stage=Stage.FULL_TEST, code=code, detail_ko=r) for r in full.reasons_ko]
        fails += _junit_failures(Stage.FULL_TEST, full.junit_problems_ko)
        return report(
            ok=False,
            stage=Stage.FULL_TEST,
            failures=fails,
            ne=ne,
            acc=acc,
            full=full,
            tree=check_tree,
            output=full.test_output,
        )

    # §8.1 item 5: not in P1a (§14 P1a, plan decision "coverage out of P1a unless cheap").
    notes.append(COVERAGE_NOTE_KO)
    return report(ok=True, stage=Stage.DONE, ne=ne, acc=acc, full=full, tree=check_tree)
