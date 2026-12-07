"""Size recomputed from the real diff (DESIGN §8.3, §9.3, §16.7).

``size = max(planned size, size of the actual diff)``. The plan only proposes a
size (§3.1); the manager recomputes it from what the candidate really changed:
changed files, changed lines, dependency changes, public API changes and
sensitive paths (auth, billing, payment, migrations, CI, ``.env*``, protected
files). A raise is recorded in the verdict and on the dashboard (§8.3), so every
signal comes with a short Korean reason.

Pure functions, no I/O: the caller passes ``gitops.Canonical.numstat`` output for
the build change (start tree -> result tree, acceptance overlay excluded, §3.1)
and, when it has them, the old and new texts of changed ``pyproject.toml`` files.

What the size drives in P1a: only the record and notes (code enforcement DN-40,
2026-12-06). The check stage stores the actual size on the attempt once
(``store.set_attempt_size``), the judge prompt gets a note when it is above the
planned size, and the merge's reuse decision reads ``effective_size``. Choosing
the rubric or the verify depth by size is P2 (§8.3 note), and so is the P2 judge
policy (breaker, per-perspective review); the thresholds below are P1a-DEFAULTs
to be tuned from measurements.
"""

from __future__ import annotations

import re
import tomllib
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

from orch import protected
from orch.gitops import GITLINK_MODE, Change, NumStat
from orch.model import Size

# --------------------------------------------------------------------------- thresholds


@dataclass(frozen=True, kw_only=True)
class SizeThresholds:
    """Upper bounds (inclusive) per size; beyond ``standard_*`` the change is large.

    P1a-DEFAULT: the design names the signals, not the numbers (§8.3). A size is
    the larger of the file-count size and the line-count size.
    """

    trivial_files: int = 1
    trivial_lines: int = 10
    small_files: int = 3
    small_lines: int = 80
    standard_files: int = 10
    standard_lines: int = 400


DEFAULT_THRESHOLDS = SizeThresholds()

#: P1a-DEFAULT: a dependency change runs third-party code at install time, so it gets
#: the security-heavy large review (§8.3 "의존성 변경 여부").
DEPENDENCY_SIZE = Size.LARGE
#: P1a-DEFAULT: the public API heuristic below raises to at least standard (§8.3 "공개 API").
PUBLIC_API_SIZE = Size.STANDARD
#: P1a-DEFAULT: a binary file cannot be read in the diff; at least standard.
BINARY_SIZE = Size.STANDARD
#: Sensitive paths and protected files (§8.3 "large / 민감 경로").
SENSITIVE_SIZE = Size.LARGE
#: §16.7: a card that takes advice from a tainted commander is judged at least standard.
UNTRUSTED_INPUTS_SIZE = Size.STANDARD

#: How many paths one Korean reason names before "외 N개".
_REASON_PATHS_MAX = 3

# --------------------------------------------------------------------------- path classes

#: Dependency manifests and lock files, matched by file name anywhere (casefolded).
#: P1a-DEFAULT: the list is ours. package.json, Cargo.toml and go.mod count as a whole
#: (scripts and metadata included); pyproject.toml counts only when its dependency
#: tables change (see ``pyproject_dependency_change``).
DEPENDENCY_NAMES = frozenset(
    name.casefold()
    for name in (
        "package.json",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        "bun.lock",
        "bun.lockb",
        "go.mod",
        "go.sum",
        "go.work",
        "go.work.sum",
        "Cargo.toml",
        "Cargo.lock",
        "Pipfile",
        "Pipfile.lock",
        "poetry.lock",
        "uv.lock",
        "pdm.lock",
        "pylock.toml",
        "setup.py",
        "Gemfile",
        "Gemfile.lock",
        "composer.json",
        "composer.lock",
    )
)
#: P1a-DEFAULT: pip requirement files and lock-like names by pattern.
DEPENDENCY_GLOBS: tuple[str, ...] = (
    "**/requirements*.txt",
    "**/requirements/*.txt",
    "**/constraints*.txt",
    "**/pylock.*.toml",
    "**/*.gemspec",
)

#: P1a-DEFAULT: files that usually define a package's public surface. A heuristic only:
#: the manager does not parse code to find exported names (§8.3 "공개 API 변경 여부").
PUBLIC_API_GLOBS: tuple[str, ...] = (
    "**/__init__.py",
    "**/*.pyi",
    "**/*.d.ts",
    "**/index.ts",
    "**/index.js",
    "**/index.mjs",
    "**/*.proto",
    "**/openapi.*",
    "**/swagger.*",
    "**/*.graphql",
)

#: P1a-DEFAULT: CI beyond protected.CI_GLOBS: the whole .github directory (CODEOWNERS,
#: dependabot, issue forms) is governance of the repository.
EXTRA_CI_GLOBS: tuple[str, ...] = (".github/**",)

AUTH = "auth"
BILLING = "billing"
MIGRATION = "migration"
CI = "ci"
ENV_FILE = "env_file"

#: Korean label per sensitive class (shown in `orch top` and the verdict record).
SENSITIVE_KO: Mapping[str, str] = {
    AUTH: "인증",
    BILLING: "결제·청구",
    MIGRATION: "DB 마이그레이션",
    CI: "CI 설정",
    ENV_FILE: "환경 변수 파일",
}

#: Path tokens per sensitive class. P1a-DEFAULT: the token lists are ours. A path is
#: split into tokens at every non-alphanumeric character and camelCase boundary, so
#: ``src/AuthService.ts`` and ``billing_api/x.py`` match, ``authors.py`` does not.
_AUTH_EXACT = frozenset({"auth", "authn", "authz", "oauth", "oauth2", "sso", "saml", "oidc"})
_AUTH_PREFIXES = ("authent", "authoriz")
_BILLING_EXACT = frozenset({"billing", "payment", "payments", "invoice", "invoices", "checkout", "stripe"})
_MIGRATION_EXACT = frozenset({"migration", "migrations", "migrate", "alembic"})

_SPLIT_RE = re.compile(r"[^A-Za-z0-9]+")
_CAMEL_RE = re.compile(r"(?<=[a-z0-9])(?=[A-Z])")


def _tokens(path: str) -> list[str]:
    out: list[str] = []
    for seg in path.split("/"):
        for part in _SPLIT_RE.split(_CAMEL_RE.sub(" ", seg)):
            if part:
                out.append(part.lower())
    return out


def sensitive_class(path: str) -> str | None:
    """The §8.3 sensitive class of ``path`` (auth, billing, migration, CI, env file), else None.

    Protected files are reported separately (``protected.is_protected``).
    """
    base = path.rsplit("/", 1)[-1].casefold()
    if base.startswith(".env") or base.endswith(".env"):
        return ENV_FILE
    if protected.matches_any(path, (*protected.CI_GLOBS, *EXTRA_CI_GLOBS), casefold=True):
        return CI
    for tok in _tokens(path):
        if tok in _AUTH_EXACT or tok.startswith(_AUTH_PREFIXES):
            return AUTH
        if tok in _BILLING_EXACT:
            return BILLING
        if tok in _MIGRATION_EXACT:
            return MIGRATION
    return None


def is_dependency_manifest(path: str) -> bool:
    """A dependency manifest or lock file (pyproject.toml is decided by its tables)."""
    base = path.rsplit("/", 1)[-1].casefold()
    return base in DEPENDENCY_NAMES or protected.matches_any(path, DEPENDENCY_GLOBS, casefold=True)


def is_public_api_path(path: str) -> bool:
    return protected.matches_any(path, PUBLIC_API_GLOBS, casefold=True)


# --------------------------------------------------------------------------- pyproject


#: Dependency parts of pyproject.toml. P1a-DEFAULT: PEP 621/735 tables plus the poetry,
#: uv, pdm and hatch dependency keys; other tool tables (ruff, mypy) never count.
def _dependency_tables(text: str | bytes | None) -> dict[str, Any] | None:
    """The dependency tables of a pyproject.toml; {} for an absent file; None if unparsable."""
    if text is None:
        return {}
    if isinstance(text, bytes):
        try:
            text = text.decode("utf-8")
        except UnicodeDecodeError:
            return None
    try:
        doc = tomllib.loads(text)
    except tomllib.TOMLDecodeError:
        return None
    project = doc.get("project") if isinstance(doc.get("project"), dict) else {}
    tool = doc.get("tool") if isinstance(doc.get("tool"), dict) else {}

    def sub(table: Any, *keys: str) -> dict[str, Any]:
        return {k: table.get(k) for k in keys} if isinstance(table, dict) else {}

    return {
        "project": sub(project, "dependencies", "optional-dependencies"),
        "dependency-groups": doc.get("dependency-groups"),
        "build-system": doc.get("build-system"),
        "poetry": sub(tool.get("poetry"), "dependencies", "dev-dependencies", "group", "source"),
        "uv": tool.get("uv"),
        "pdm": sub(tool.get("pdm"), "dev-dependencies", "source"),
        "hatch-envs": sub(tool.get("hatch"), "envs"),
    }


def pyproject_texts(
    changes: Iterable[Change], read_text: Callable[[str], str | None]
) -> dict[str, tuple[str | None, str | None]]:
    """``actual_size(pyproject_texts=)`` for the changed pyproject.toml and package.json
    files in ``changes`` (their protected test settings are compared, §9.3).

    ``read_text(blob)`` gives a blob's whole text, or None when it cannot (binary,
    cut at a size limit). A side that is absent (added or deleted file) is None. A
    file with an unreadable side or a gitlink is left out, so ``actual_size`` counts
    it on the strict side.
    """
    out: dict[str, tuple[str | None, str | None]] = {}
    for ch in changes:
        partial = protected.is_pyproject(ch.path) or protected.is_package_json(ch.path)
        if not partial or GITLINK_MODE in (ch.old_mode, ch.new_mode):
            continue
        sides: list[str | None] = []
        for blob in (ch.old_blob, ch.new_blob):
            text = None if blob is None else read_text(blob)
            if blob is not None and text is None:
                break
            sides.append(text)
        else:
            out[ch.path] = (sides[0], sides[1])
    return out


def pyproject_dependency_change(old_text: str | bytes | None, new_text: str | bytes | None) -> bool:
    """True when the dependency tables differ. ``None`` means the file is absent.

    A text that does not parse counts as a change unless both are identical (strict side).
    """
    if old_text == new_text:
        return False
    old, new = _dependency_tables(old_text), _dependency_tables(new_text)
    if old is None or new is None:
        return True
    return old != new


# --------------------------------------------------------------------------- assessment


@dataclass(frozen=True, kw_only=True)
class SizeAssessment:
    """Size of the actual diff (§8.3) and the signals behind it."""

    size: Size
    #: A sensitive path or protected file changed (§8.3 "민감 경로"): the P2 policy
    #: runs the per-perspective review for these whatever the size says.
    sensitive: bool
    #: Short Korean reasons, one per signal that set or raised the size.
    reasons_ko: tuple[str, ...]
    files: int
    lines: int
    binary_files: tuple[str, ...] = ()
    dependency_paths: tuple[str, ...] = ()
    public_api_paths: tuple[str, ...] = ()
    #: path -> Korean reason label (sensitive class or protected reason).
    sensitive_paths: Mapping[str, str] = field(default_factory=dict)


def _size_by(count: int, trivial: int, small: int, standard: int) -> Size:
    if count <= trivial:
        return Size.TRIVIAL
    if count <= small:
        return Size.SMALL
    if count <= standard:
        return Size.STANDARD
    return Size.LARGE


def _named(paths: Sequence[str]) -> str:
    shown = ", ".join(paths[:_REASON_PATHS_MAX])
    rest = len(paths) - _REASON_PATHS_MAX
    return shown + (f" 외 {rest}개" if rest > 0 else "")


def actual_size(
    numstat: Sequence[NumStat],
    paths: Iterable[str] = (),
    *,
    acceptance_paths: Iterable[str] = (),
    pyproject_texts: Mapping[str, tuple[str | bytes | None, str | bytes | None]] | None = None,
    thresholds: SizeThresholds = DEFAULT_THRESHOLDS,
) -> SizeAssessment:
    """Size of the diff from its numstat (§8.3).

    ``paths``: changed paths numstat may not list (the caller's ``gitops.changes``),
    merged with the numstat paths. ``acceptance_paths``: acceptance globs, protected
    (§9.3). ``pyproject_texts``: ``{path: (old, new)}`` for changed pyproject.toml
    files; a changed pyproject.toml missing here counts as a dependency change (the
    strict side) and as a protected change (its test tables may have moved).
    """
    acceptance = tuple(acceptance_paths)
    texts = dict(pyproject_texts or {})
    lines = 0
    binary: list[str] = []
    all_paths: list[str] = []
    seen: set[str] = set()
    for ns in numstat:
        if ns.added is None or ns.deleted is None:
            binary.append(ns.path)
        else:
            lines += ns.added + ns.deleted
        if ns.path not in seen:
            seen.add(ns.path)
            all_paths.append(ns.path)
    for p in paths:
        if p not in seen:
            seen.add(p)
            all_paths.append(p)

    deps: list[str] = []
    api: list[str] = []
    sensitive: dict[str, str] = {}
    for p in all_paths:
        reason = protected.is_protected(p, acceptance_paths=acceptance)
        if reason is not None:
            sensitive[p] = "보호 파일(" + protected.REASON_KO[reason] + ")"
        elif (cls := sensitive_class(p)) is not None:
            sensitive[p] = SENSITIVE_KO[cls]
        if protected.is_pyproject(p):
            if p in texts:
                old, new = texts[p]
                dep_change = pyproject_dependency_change(old, new)
                test_change = protected.pyproject_protected_change(old, new)
            else:
                dep_change = test_change = True  # cannot prove otherwise: the strict side
            if dep_change:
                deps.append(p)
            if test_change:
                sensitive.setdefault(p, "보호 파일(" + protected.REASON_KO[protected.PYPROJECT] + ")")
        elif is_dependency_manifest(p):
            deps.append(p)
            if protected.is_package_json(p) and (
                p not in texts or protected.package_json_protected_change(*texts[p])
            ):  # its jest/babel keys are test config (§9.3); strict when unread
                sensitive.setdefault(p, "보호 파일(" + protected.REASON_KO[protected.PACKAGE_JSON] + ")")
        if is_public_api_path(p):
            api.append(p)

    t = thresholds
    by_files = _size_by(len(all_paths), t.trivial_files, t.small_files, t.standard_files)
    by_lines = _size_by(lines, t.trivial_lines, t.small_lines, t.standard_lines)
    size = Size.max(by_files, by_lines)
    reasons: list[str] = []
    if by_files.rank > Size.TRIVIAL.rank:
        reasons.append(f"변경 파일 {len(all_paths)}개")
    if by_lines.rank > Size.TRIVIAL.rank:
        reasons.append(f"변경 줄 {lines}줄")
    if binary:
        size = Size.max(size, BINARY_SIZE)
        reasons.append(f"바이너리 파일 변경: {_named(binary)}")
    if api:
        size = Size.max(size, PUBLIC_API_SIZE)
        reasons.append(f"공개 API일 수 있는 파일: {_named(api)}")
    if deps:
        size = Size.max(size, DEPENDENCY_SIZE)
        reasons.append(f"의존성 변경: {_named(deps)}")
    if sensitive:
        size = Size.max(size, SENSITIVE_SIZE)
        items = [f"{p} ({label})" for p, label in sensitive.items()]
        reasons.append(f"민감 경로: {_named(items)}")
    return SizeAssessment(
        size=size,
        sensitive=bool(sensitive),
        reasons_ko=tuple(reasons),
        files=len(all_paths),
        lines=lines,
        binary_files=tuple(binary),
        dependency_paths=tuple(deps),
        public_api_paths=tuple(api),
        sensitive_paths=sensitive,
    )


def effective_size(planned: Size, actual: Size | SizeAssessment, *, untrusted_inputs: bool = False) -> Size:
    """``max(planned, actual)`` (§8.3); at least standard for ``untrusted_inputs`` cards (§16.7)."""
    got = actual.size if isinstance(actual, SizeAssessment) else Size(actual)
    size = Size.max(Size(planned), got)
    if untrusted_inputs:
        size = Size.max(size, UNTRUSTED_INPUTS_SIZE)
    return size


def raise_note_ko(planned: Size, actual: SizeAssessment, *, untrusted_inputs: bool = False) -> str | None:
    """Korean note for the verdict record and dashboard when the size went up, else None (§8.3)."""
    final = effective_size(planned, actual, untrusted_inputs=untrusted_inputs)
    if final.rank <= Size(planned).rank:
        return None
    why = list(actual.reasons_ko) if actual.size.rank > Size(planned).rank else []
    if untrusted_inputs and UNTRUSTED_INPUTS_SIZE.rank > Size.max(Size(planned), actual.size).rank:
        why.append("오염된 지휘관 조언을 받은 카드")
    return f"크기 상향: {Size(planned).value} → {final.value}" + (f" ({'; '.join(why)})" if why else "")
