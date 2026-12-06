"""§8.1 item 1: path, symlink and protected-file check. Never runs repository code.

Input is the list of changed paths the manager collected itself (§7.1 R1: from
the work tree with its own git dir, never from the worker's .git), as
``PathChange`` records. The git layer adapts its diff output to this shape:
renames and copies are passed as a delete plus an add, and a deletion counts
as a change like any other.

Rules, each with its own failure code:

- ``bad_path``: not a clean repo-relative POSIX path, or a ``.git`` segment.
- ``outside_owns``: every changed path must match the card's ``owns_paths``
  (exact case, the strict side).
- ``control_file``: orchestrator control files (§9.3) FAIL for every kind,
  plan included.
- ``protected``: other protected files (§9.3, §7.2) FAIL unless kind=plan.
- ``import_hijack``: conftest/sitecustomize/usercustomize/``*.pth``/bytecode,
  native modules (``*.so``, ``*.node``), package metadata (``*.dist-info``,
  ``*.egg-info``) and top-level modules at the repo root or directly under
  ``src/`` that the R2 runner would import in place of its own (the runner, the
  standard library modules it imports, measured, and the plugins the base test
  config names with ``-p``; ``protected.is_import_hijack``) (§8.1 item 1) FAIL
  unless kind=plan (§9.3: conftest only through plan). Deleting such a top-level
  module is fine: the runner then imports its own.
- ``pyproject_test_config``: a pyproject.toml change that touches its pytest
  or coverage tables, or one whose contents were not supplied (strict).
- ``package_json_test_config``: the same for package.json's ``jest`` and
  ``babel`` keys (``protected.PACKAGE_JSON_TEST_KEYS``).
- ``acceptance_modified``: on the build diff, a build card touched a file
  under any acceptance path (§3.1: the build diff excludes the overlay, so any
  change there is the worker's). Test cards write their own acceptance paths;
  chore cards may not touch them; plan cards may (protected, plan only).
- ``test_added`` / ``test_modified``: a build card added, modified or deleted
  a test file (``checks.is_test_file``, plus the files the repository's
  pytest config makes pytest collect, ``extra_test_globs`` and
  ``extra_test_paths``). P1a-DEFAULT
  (§8.1 items 1 and 3): test code runs in the same process as the acceptance
  tests and the base-passing tests and can patch them in ways no static rule
  sees, so a build card's own test file could neither run in its check nor be
  merged unrun (it would then run in every later card's check). The tests a
  build needs come from its test card (the pinned acceptance tests) or from a
  chore card.
- ``symlink``: symlinks are refused unless the card allows them; then the
  resolved target must stay inside ``owns_paths`` and off protected files.
- ``submodule``: gitlinks (mode 160000) are refused (P1a-DEFAULT).
- ``bad_status``: a status other than A, M, D, T.
"""

from __future__ import annotations

from collections.abc import Collection, Iterable, Mapping, Sequence
from dataclasses import dataclass

from orch import protected as prot
from orch.checks import CheckFailure, is_test_file
from orch.model import CardKind, CardSpec

MODE_SYMLINK = "120000"
MODE_GITLINK = "160000"
STATUSES = frozenset({"A", "M", "D", "T"})

#: Most symlink hops followed inside the change set before giving up (strict).
_MAX_LINK_HOPS = 8

TEST_ADDED_KO = (
    "build 카드는 테스트 파일을 더할 수 없습니다. 테스트는 test 카드(수락 테스트)나 chore 카드가 씁니다"
)


@dataclass(frozen=True)
class PathChange:
    """One changed path. Modes are git octal strings ("100644", "100755", "120000", "160000")."""

    path: str
    status: str  # "A" added, "M" modified, "D" deleted, "T" type changed
    new_mode: str | None = None  # None when deleted
    old_mode: str | None = None  # None when added
    symlink_target: str | None = None  # link text when new_mode is 120000


def clean_path_problem(path: str) -> str | None:
    """Korean reason when ``path`` is not a clean repo-relative POSIX path, else None."""
    if not path:
        return "경로가 비어 있습니다"
    if path.startswith("/") or path.startswith("~"):
        return "절대 경로입니다"
    if "\\" in path or "\x00" in path:
        return "경로에 쓸 수 없는 문자가 있습니다"
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in path):
        return "경로에 제어 문자가 있습니다"
    segs = path.split("/")
    if any(s in ("", ".", "..") for s in segs):
        return "경로에 빈 칸, '.', '..'이 있습니다"
    if any(s.casefold() == ".git" for s in segs):
        return "'.git' 아래 경로는 바꿀 수 없습니다"
    return None


def check(
    changes: Iterable[PathChange],
    *,
    kind: CardKind,
    owns_paths: Iterable[str],
    acceptance_paths: Iterable[str],
    build_diff: bool = True,
    allow_symlinks: bool = False,
    base_symlinks: Mapping[str, str] | None = None,
    pyproject_texts: Mapping[str, tuple[str | bytes | None, str | bytes | None]] | None = None,
    extra_test_globs: Iterable[str] = (),
    extra_test_paths: Collection[str] = (),
    plugin_modules: Iterable[str] = (),
    test_roots: Sequence[str] = (),
    shadow_names: Iterable[str] | None = None,
) -> list[CheckFailure]:
    """Run §8.1 item 1 on one card's change set. Empty list means pass.

    ``acceptance_paths``: every acceptance glob of the goal (other test cards'
    included). ``build_diff``: the changes are the build diff against the
    start tree (base + acceptance overlay, §3.1). With False (for example the
    merge candidate against the base, which carries the overlay as additions)
    the acceptance-path rule is skipped; the caller then verifies those files
    against the pinned hashes (§8.1 item 3). ``allow_symlinks`` is not in the
    P1a card schema; it is kept for later card fields. ``base_symlinks`` maps
    links already in the start tree to their targets, so an allowed link is
    followed through them. ``pyproject_texts``
    maps a changed pyproject.toml or package.json path to (old, new) contents;
    None stands for an absent file. ``extra_test_globs`` / ``extra_test_paths``: files that
    count as tests besides ``checks.is_test_file`` (what the base's pytest
    config collects; the paths are doctest text files holding an example).
    ``plugin_modules``: dotted modules the base test config loads with ``-p``.
    ``test_roots``: where the base's pytest config searches (``checks.is_test_file``).
    ``shadow_names``: import-shadow names measured on the R2 image in use (DN-32,
    ``protected.parse_shadow_probe``); None: the built-in lists only.
    """
    owns = tuple(owns_paths)
    shadows = None if shadow_names is None else frozenset(shadow_names)
    roots = tuple(test_roots)
    plugins = tuple(plugin_modules)
    extra = tuple(extra_test_globs)
    extra_paths = frozenset(extra_test_paths)
    acc = tuple(acceptance_paths)
    texts = pyproject_texts or {}
    changes = list(changes)
    links: dict[str, str | None] = dict(base_symlinks or {})
    for c in changes:
        links.pop(c.path, None)
    for c in changes:
        if c.new_mode == MODE_SYMLINK and c.status != "D":
            links[c.path] = c.symlink_target
    out: list[CheckFailure] = []

    def fail(code: str, path: str, detail: str) -> None:
        out.append(CheckFailure(code, path, detail))

    for c in changes:
        path = c.path
        problem = clean_path_problem(path)
        if problem:
            fail("bad_path", path, problem)
            continue
        if c.status not in STATUSES:
            fail("bad_status", path, f"알 수 없는 변경 종류 '{c.status}'")
            continue
        if not prot.matches_any(path, owns):
            fail("outside_owns", path, "카드의 owns_paths 밖을 바꿨습니다")

        reason = prot.is_protected(path)
        if reason == prot.CONTROL:
            fail("control_file", path, "오케스트레이터 제어 파일은 어떤 카드도 바꿀 수 없습니다")
        elif kind is not CardKind.PLAN:
            # Deleting a module that shadows one the runner imports lets the runner's own load.
            if prot.is_import_hijack(
                path, shadow=c.status != "D", plugin_modules=plugins, shadow_names=shadows
            ):
                msg = (
                    "임포트 가로채기 파일(conftest, .pth, .pyc, 네이티브 모듈 .so·.node, "
                    "패키지 메타데이터 .dist-info·.egg-info, "
                    "저장소 맨 위나 src/ 바로 아래에서 러너가 불러오는 러너·표준 라이브러리·플러그인 "
                    "모듈 이름을 쓰는 모듈)은 plan 카드만 바꿉니다"
                )
                fail("import_hijack", path, msg)
            elif c.status == "A" and prot.is_stdlib_module(path):
                # U2: a new root or src/ module with a standard library name would replace
                # that module in the test process (statistics, asyncio, ...). P1a-DEFAULT.
                fail("import_hijack", path, prot.NEW_STDLIB_MODULE_KO)
            elif reason is not None:
                fail("protected", path, f"보호 파일({prot.REASON_KO[reason]})은 plan 카드만 바꿉니다")
            if prot.is_pyproject(path):
                if path not in texts:
                    fail("pyproject_test_config", path, "pyproject.toml 내용을 확인하지 못했습니다")
                elif prot.pyproject_protected_change(*texts[path]):
                    fail("pyproject_test_config", path, "pyproject.toml의 테스트 설정은 plan 카드만 바꿉니다")
            if prot.is_package_json(path):
                if path not in texts:
                    fail("package_json_test_config", path, "package.json 내용을 확인하지 못했습니다")
                elif prot.package_json_protected_change(*texts[path]):
                    fail(
                        "package_json_test_config",
                        path,
                        "package.json의 jest·babel 설정은 plan 카드만 바꿉니다",
                    )

        in_acceptance = prot.matches_any(path, acc, casefold=True)
        if in_acceptance and (kind is CardKind.CHORE or (kind is CardKind.BUILD and build_diff)):
            fail("acceptance_modified", path, "수락 테스트 경로를 바꿨습니다")

        is_test = path in extra_paths or _is_test(path, extra, roots)
        if kind is CardKind.BUILD and not in_acceptance and is_test:
            if c.status == "A":
                fail("test_added", path, TEST_ADDED_KO)
            else:
                fail("test_modified", path, "기존 테스트 파일은 고치거나 지울 수 없습니다")

        if c.status != "D" and c.new_mode == MODE_GITLINK:
            fail("submodule", path, "하위 모듈(gitlink)은 넣을 수 없습니다")

        if c.status != "D" and c.new_mode == MODE_SYMLINK:
            if not allow_symlinks:
                fail("symlink", path, "심볼릭 링크는 쓸 수 없습니다")
            else:
                detail = _symlink_problem(path, links, owns, shadows)
                if detail:
                    fail("symlink", path, detail)
    return out


def check_card(
    changes: Iterable[PathChange],
    spec: CardSpec,
    *,
    acceptance_paths: Iterable[str],
    build_diff: bool = True,
    allow_symlinks: bool = False,
    base_symlinks: Mapping[str, str] | None = None,
    pyproject_texts: Mapping[str, tuple[str | bytes | None, str | bytes | None]] | None = None,
    extra_test_globs: Iterable[str] = (),
    extra_test_paths: Collection[str] = (),
    plugin_modules: Iterable[str] = (),
    test_roots: Sequence[str] = (),
    shadow_names: Iterable[str] | None = None,
) -> list[CheckFailure]:
    """``check`` with kind and owns_paths taken from the card."""
    return check(
        changes,
        kind=spec.kind,
        owns_paths=spec.owns_paths,
        acceptance_paths=acceptance_paths,
        build_diff=build_diff,
        allow_symlinks=allow_symlinks,
        base_symlinks=base_symlinks,
        pyproject_texts=pyproject_texts,
        extra_test_globs=extra_test_globs,
        extra_test_paths=extra_test_paths,
        plugin_modules=plugin_modules,
        test_roots=test_roots,
        shadow_names=shadow_names,
    )


#: Rules that need file contents (DN-03): the snapshot scope facts leave them to the
#: full check after the run, which stays the canonical one.
CONTENT_RULES = frozenset({"pyproject_test_config", "package_json_test_config"})


def path_rule_violations(
    changes: Iterable[PathChange],
    spec: CardSpec,
    *,
    acceptance_paths: Iterable[str],
    extra_test_globs: Iterable[str] = (),
    plugin_modules: Iterable[str] = (),
    test_roots: Sequence[str] = (),
) -> tuple[tuple[str, str], ...]:
    """(rule, path) pairs of the path rules above on a build diff, for a collector
    snapshot (DN-03, §5 '범위 이탈'). The same code as ``check_card``, without the
    rules that read file contents (``CONTENT_RULES``) and without symlink targets or
    doctest files, which also need contents. Sorted, each pair once."""
    failures = check_card(
        changes,
        spec,
        acceptance_paths=acceptance_paths,
        extra_test_globs=extra_test_globs,
        plugin_modules=plugin_modules,
        test_roots=test_roots,
    )
    return tuple(sorted({(f.code, f.path or "") for f in failures if f.code not in CONTENT_RULES}))


def _is_test(path: str, extra: tuple[str, ...], roots: tuple[str, ...] = ()) -> bool:
    return is_test_file(path, test_roots=roots) or prot.matches_any(path, extra, casefold=True)


def _resolve(path: str, links: Mapping[str, str | None]) -> tuple[str | None, str | None]:
    """Lexical realpath over the known links: (resolved path, None) or (None, Korean reason).

    Components are walked one by one, so a link in a parent directory is
    followed before a later ``..`` is applied, as the kernel would.
    """
    pending = path.split("/")
    done: list[str] = []
    hops = 0
    while pending:
        part = pending.pop(0)
        if part in ("", "."):
            continue
        if part == "..":
            if not done:
                return None, "링크가 저장소 밖을 가리킵니다"
            done.pop()
            continue
        here = "/".join([*done, part])
        if here not in links:
            done.append(part)
            continue
        hops += 1
        if hops > _MAX_LINK_HOPS:
            return None, "링크를 너무 여러 번 거치거나 순환합니다"
        target = links[here]
        if not target:
            return None, "링크 대상이 비어 있습니다"
        if target.startswith(("/", "~")) or "\\" in target or "\x00" in target:
            return None, "링크가 저장소 밖(절대 경로)을 가리킵니다"
        pending = target.split("/") + pending
    if not done:
        return None, "링크가 저장소 맨 위를 가리킵니다"
    return "/".join(done), None


def _symlink_problem(
    path: str, links: Mapping[str, str | None], owns: tuple[str, ...], shadows: frozenset[str] | None = None
) -> str | None:
    """Judge an allowed symlink by where it really points (§8.1 item 1)."""
    resolved, problem = _resolve(path, links)
    if problem or resolved is None:
        return problem or "링크 대상을 알 수 없습니다"
    if clean_path_problem(resolved):
        return "링크 대상 경로가 올바르지 않습니다"
    if not prot.matches_any(resolved, owns):
        return "링크 대상이 owns_paths 밖입니다"
    if prot.is_protected(resolved) or prot.is_import_hijack(resolved, shadow_names=shadows):
        return "링크가 보호 파일을 가리킵니다"
    return None
