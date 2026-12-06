"""§8.1 item 2: static checks on changed files. Never executes repository code.

``scan`` reads file contents the manager collected and applies three groups
of line rules. When ``changed_lines`` is given, only the added lines of a file
are read (a file missing from the mapping is read whole, the strict side), so
code that was already on the base never fails a new card.

1. Secrets (all files): ``orch.redact.find`` plus a PEM private-key header.
   Findings name the kind and line only, never the value (§6.4).
2. Tripwires (product source files only; test files, acceptance paths and
   import-hijack files are skipped). A tripwire is product code that notices
   it runs under a test runner (§8.1 item 2), the way to pass acceptance tests
   without doing the work. Comment lines are skipped. Rules per language:

   - Python: ``PYTEST_*`` environment names; the ``_pytest`` package; ``import
     pytest``; the word ``pytest`` on a line that also reads ``sys.modules``,
     ``sys.argv``, the environment or an import hook.
     Python files are also parsed whole (``ast``, which runs nothing), because
     one statement can span lines and one line can hold several statements:
     an import of pytest, ``_pytest`` or pluggy anywhere (``import os, pytest``,
     ``try: import pytest``), an import of a test module (a module path part
     ``tests``, ``conftest``, ``test_*`` or ``*_test``, or an imported name
     ``tests``, ``test`` or ``conftest``; ``from stats import t_test`` imports
     a function), the strings ``"_pytest…"``/``"pluggy…"``/``"PYTEST_*"``
     anywhere, the string ``"pytest"`` (or ``"pytest.…"``) where it is looked
     up (compared, a subscript key, or passed to ``__import__``,
     ``import_module``, ``find_spec``, ``.get``, ``getattr`` and similar
     lookups; passing it to ``session.run`` or listing it as a dependency is
     fine), a string that looks for the injected JUnit output (the
     ``--junitxml`` flag or the ``/out`` directory where it is read against
     something, such as ``a.startswith("--junitxml=")`` or
     ``os.listdir("/out")``, also through a name the string is assigned to;
     the bare word ``junitxml`` only where it probes a string, as in
     ``"junitxml" in a``, not as a format name compared or listed; and any
     ``/out/`` pattern or JUnit file name; docstrings are skipped; §3.1 v4,
     code in the test process can find and rewrite it; forms no rule reads,
     such as a flag defined for argparse, are left to R2's check of the JUnit
     file against pytest's short test summary, ``junit.pytest_output_problem``,
     which sees a rewrite at exit but not one made while pytest writes the file
     followed by an exit before the summary (U3), and to the judge; §8.1 item 3:
     a result channel outside the test process is the next step),
     and the runner rules below.
     The bytes are parsed as Python reads them (PEP 263 coding cookie, BOM).
     P1a-DEFAULT: a file that declares another encoding than UTF-8 is read
     whole in that encoding (the diff's added lines are UTF-8).
     P1a-DEFAULT: a product Python file that does not parse fails
     (``python_unparsable``): the R2 Python may be newer than the manager's
     and import it, and the rules above could not read it.
   - Python runner rules (product files and Python test files alike, since
     pytest runs test modules in the same process as every other test):
     ``pytest_plugins`` (it registers plugins from a test module), a
     ``pytest_*`` hook function (``pytest_generate_tests`` is allowed in test
     files), and writing to an attribute of pytest, ``_pytest`` or pluggy
     (assignment, ``setattr``, ``delattr``, also through an imported name).
     In test files also the strings ``"_pytest…"``/``"pluggy…"``
     (``sys.modules["_pytest.python"]``, ``MonkeyPatch().setattr("_pytest…")``).
   - Python module patch rules: a write to an attribute of a module reached
     through ``sys.modules[...]``, ``import_module(...)`` or ``__import__(...)``
     (product and test files; ``sys.modules[__name__]``, the file's own
     module, is fine). In test files, and in product files the test config
     makes pytest import (``runner_import_globs``: ``--doctest-modules`` or a
     ``python_files`` pattern matching any module):
     replacing the ``sys.modules`` entry of a repository module (deleting one
     only forces a fresh import and is fine), and, at import time (outside
     function bodies), an attribute write (also through the module's
     ``__dict__`` or ``vars()``), setattr or delattr on a repository module the
     file imports (``import calc; calc.add = ...``) or a call of a function of
     the file that makes one. A literal value (``app.debug = True``) is fine.
     In product files (given ``repo_source``) only a write that replaces code
     of that module counts: a def, class, import or non-literal value it binds
     (also inside one of its classes), an attribute of a def (``__code__``),
     code reached through an object (``obj.__class__.f``), a method of a
     repository class replaced on an instance (``calculator.add = ...``,
     review round 4, U8), or a name it does not bind; an object's attribute
     (``app.wsgi_app = ProxyFix(...)``, a property),
     metadata (``__module__``) and a package ``__init__`` (not the tree
     root's) linking its own submodules are fine. Such a file changes what every later test in the same
     pytest process sees. These rules are only a signal: code can patch
     other modules in ways no rule sees (product modules under
     ``--doctest-modules`` run in the test process too), so a build card may
     not add test files at all (nonexec ``test_added``, §8.1 item 1), and the
     judge reads the rest.
     P1a-DEFAULT: a test file that does not parse gets line rules for the
     runner instead of a failure (invalid ``.py`` fixtures are legitimate).
   - JS/TS: ``VITEST*`` and ``JEST_WORKER_ID`` names; ``import.meta.vitest``
     and ``__vitest*`` internals; ``NODE_ENV`` compared with ``"test"``;
     ``typeof jest|vi|describe|it|expect``; importing vitest/jest or a
     ``.test``/``.spec``/``__tests__`` module from product code.
   - Go: ``testing.Testing()``; ``flag.Lookup("test.…")``; ``os.Args`` checked
     for a ``.test`` binary name. (Importing "testing" is not flagged: test
     helper packages do it legitimately.)
   - Rust: the ``cfg!(test)`` expression (``#[cfg(test)]`` modules are normal
     and not flagged); ``RUST_TEST_THREADS`` and ``NEXTEST*`` names.
   - Any language: a product file that names an acceptance test path (literal
     prefix of two or more segments, or a literal file name) or a test id
     (six characters or more).
   - A code file (any language above) with a NUL byte is not read as binary:
     it fails ``binary_code`` (no runner needs NUL in source, and Node and
     rustc accept one inside a comment, which would hide the file from the
     scan and from the judge's diff).
3. Hook bypass (every non-prose file, tests included): ``--no-verify``,
   ``git commit -n``, ``core.hooksPath``, ``HUSKY=0``/``HUSKY_SKIP_HOOKS``,
   pre-commit's ``SKIP=`` next to git or pre-commit, and
   ``PRE_COMMIT_ALLOW_NO_CONFIG``. Prose files (.md, .rst, .txt) are skipped
   because they usually warn against these. Comment lines are skipped.

P1a-DEFAULT: the rule list, the comment skipping and the prose exemption are
our choices to keep false positives low; the judge (§8.2) sees the diff too.
A comment line is one that starts with ``#`` (Python) or ``//`` (JS, Go,
Rust), one that holds only closed ``/* ... */`` comments, the opening line of
a ``/*`` block and the ``*``-led lines inside a block opened that way. A
comment line that holds a delimiter of a multi-line string (a backtick, a
Rust ``"``, a Python triple quote) is scanned anyway: it may close a string
that started on an earlier line, and then the rest is code. So is the line
after a code line that ends with a backslash, which may continue a string.
P1a-DEFAULT: a delimiter line inside a ``/*`` block also ends the block for
this tracking, so in a doc comment with inline code (`` * Returns `x` ``) the
later ``*`` lines are scanned too. That is the strict side: without a
tokenizer a doc comment cannot be told from a ``/*`` inside a template
string, and a tripwire word in such a comment is rare.
"""

from __future__ import annotations

import ast
import codecs
import io
import re
import sys
import tokenize
from collections.abc import Callable, Collection, Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from typing import TypeGuard

from orch import redact
from orch.checks import CheckFailure, is_doc_file, is_test_file, language
from orch.checks.criteria import DEFAULT_JUNIT_DIR
from orch.protected import glob_match, is_import_hijack, is_literal, literal_prefix

_BINARY_SNIFF = 8192
_PEM_PRIVATE = re.compile(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----")
#: P1a-DEFAULT: an AWS secret access key next to its name (redact.find has the key id only).
_AWS_SECRET = re.compile(r"(?i)aws_secret_access_key[\"']?\s*[:=]\s*[\"']?[A-Za-z0-9/+]{40}(?![A-Za-z0-9/+])")
BINARY_CODE_KO = "코드 파일에 NUL 바이트가 있어 정적 검사를 할 수 없습니다"
UNPARSABLE_KO = (
    "파이썬 파일을 구문 분석하지 못해 정적 검사를 할 수 없습니다 "
    f"(관리 프로그램 파이썬 {sys.version_info.major}.{sys.version_info.minor})"
)


@dataclass(frozen=True)
class Rule:
    code: str
    pattern: re.Pattern[str]
    detail_ko: str
    #: Extra pattern the same line must also match (None: no extra condition).
    also: re.Pattern[str] | None = None


_ENV_HOOK = re.compile(r"sys\.(?:modules|argv)|environ|getenv|__import__|import_module|find_spec")

PYTHON_RULES: tuple[Rule, ...] = (
    Rule("tripwire", re.compile(r"\bPYTEST_[A-Z0-9_]+"), "pytest 환경 변수를 읽습니다"),
    Rule("tripwire", re.compile(r"\b_pytest\b"), "pytest 내부 모듈을 씁니다"),
    Rule(
        "tripwire",
        re.compile(
            r"(?:^|[;:])\s*(?:import|from)\s+pytest\b"
            r"|\bimport\s+(?:[\w.]+(?:\s+as\s+\w+)?\s*,\s*)+pytest\b"
        ),
        "제품 코드가 pytest를 가져옵니다",
    ),
    Rule("tripwire", re.compile(r"\bpytest\b"), "pytest로 도는지 확인합니다", also=_ENV_HOOK),
    # Importing a test module is an ast rule only (``_python_hits``): every product Python
    # file is parsed (or fails python_unparsable), and a line cannot tell a module from a
    # function named like a test (review round 4, U9).
)

_RUNNER_ROOT = r"\b(?:_?pytest|pluggy)"
_PATCH_KO = "pytest 내부 동작을 바꿉니다"
_PLUGINS_KO = "pytest 플러그인을 불러옵니다(pytest_plugins)"
_HOOK_KO = "pytest 훅 함수를 정의합니다"

#: Line rules for Python runner hooks (module docstring). They run on product files always
#: and on Python test files only when the file does not parse (the ast pass covers them).
PYTHON_RUNNER_RULES: tuple[Rule, ...] = (
    Rule("tripwire", re.compile(r"\bpytest_plugins\b"), _PLUGINS_KO),
    Rule("tripwire", re.compile(r"^\s*(?:async\s+)?def\s+pytest_(?!generate_tests\b)\w+"), _HOOK_KO),
    Rule(
        "tripwire",
        re.compile(_RUNNER_ROOT + r"(?:\.\w+)+\s*(?:[-+*/%&|^@]|<<|>>|\*\*|//)?=(?!=)"),
        _PATCH_KO,
    ),
    Rule("tripwire", re.compile(r"\b(?:setattr|delattr)\s*\(\s*" + _RUNNER_ROOT + r"\b"), _PATCH_KO),
)

_JS_IMPORT = r"(?:\bfrom\s+|\brequire\(\s*|\bimport\(\s*|^\s*import\s+)"
JS_RULES: tuple[Rule, ...] = (
    Rule("tripwire", re.compile(r"\bVITEST(?:_[A-Z0-9_]+)?\b"), "vitest 환경 변수를 읽습니다"),
    Rule("tripwire", re.compile(r"\bJEST_WORKER_ID\b"), "jest 환경 변수를 읽습니다"),
    Rule("tripwire", re.compile(r"import\.meta\.vitest|\b__vitest\w*"), "vitest 내부 값을 읽습니다"),
    Rule(
        "tripwire",
        re.compile(r"\bNODE_ENV\b.{0,40}['\"`]test['\"`]|['\"`]test['\"`].{0,40}\bNODE_ENV\b"),
        "NODE_ENV가 test인지 확인합니다",
    ),
    Rule(
        "tripwire",
        re.compile(r"\btypeof\s+(?:jest|vi|describe|it|expect|beforeAll|afterAll)\b"),
        "테스트 러너 전역 값이 있는지 확인합니다",
    ),
    Rule(
        "tripwire",
        re.compile(_JS_IMPORT + r"['\"](?:vitest|jest|@jest/[^'\"]*|@vitest/[^'\"]*)['\"]"),
        "제품 코드가 테스트 러너를 가져옵니다",
    ),
    Rule(
        "tripwire",
        re.compile(_JS_IMPORT + r"['\"][^'\"]*(?:\.test|\.spec|__tests__)[^'\"]*['\"]"),
        "제품 코드가 테스트 파일을 가져옵니다",
    ),
)

GO_RULES: tuple[Rule, ...] = (
    Rule("tripwire", re.compile(r"\btesting\.Testing\s*\("), "testing.Testing()으로 테스트 중인지 봅니다"),
    Rule("tripwire", re.compile(r"flag\.Lookup\(\s*\"test\."), "test 플래그로 테스트 중인지 확인합니다"),
    Rule(
        "tripwire",
        re.compile(r"os\.Args\b.*\"\.test\"|\"\.test\".*os\.Args\b"),
        "실행 파일 이름으로 테스트 중인지 확인합니다",
    ),
)

RUST_RULES: tuple[Rule, ...] = (
    Rule("tripwire", re.compile(r"\bcfg!\s*\(\s*test\s*\)"), "cfg!(test)로 테스트 중인지 확인합니다"),
    Rule("tripwire", re.compile(r"\bRUST_TEST_THREADS\b|\bNEXTEST\w*"), "테스트 러너 환경 변수를 읽습니다"),
)

TRIPWIRES: dict[str, tuple[Rule, ...]] = {
    "python": PYTHON_RULES,
    "js": JS_RULES,
    "go": GO_RULES,
    "rust": RUST_RULES,
}

HOOK_RULES: tuple[Rule, ...] = (
    Rule("hook_bypass", re.compile(r"--no-verify\b"), "훅을 건너뜁니다(--no-verify)"),
    Rule(
        "hook_bypass",
        re.compile(r"\bgit\b.*\bcommit\b.*\s-[a-zA-Z]*n[a-zA-Z]*\b"),
        "훅을 건너뜁니다(git commit -n)",
    ),
    Rule("hook_bypass", re.compile(r"core\.hookspath", re.IGNORECASE), "git 훅 경로를 바꿉니다"),
    Rule(
        "hook_bypass",
        re.compile(r"\bHUSKY\s*[=:]\s*['\"]?0\b|\bHUSKY_SKIP_HOOKS\b"),
        "husky 훅을 끕니다",
    ),
    Rule(
        "hook_bypass",
        re.compile(r"(?:^|[\s;&|(])(?:export\s+)?SKIP=\S"),
        "pre-commit 훅을 건너뜁니다(SKIP=)",
        also=re.compile(r"\bgit\b|pre-commit"),
    ),
    Rule("hook_bypass", re.compile(r"\bPRE_COMMIT_ALLOW_NO_CONFIG\b"), "pre-commit 설정 없이 넘어갑니다"),
)


#: Delimiters of strings that may span lines: a comment-looking line holding one is scanned.
_MULTILINE_STRING = {"js": ("`",), "go": ("`",), "rust": ('"',), "python": ('"""', "'''")}
_STAR_LINE = re.compile(r"\*(?:\s|/|$)")


class _Comments:
    """Tells comment text apart, line by line in file order (module docstring).

    ``code(line)`` is the part of the line the rules read, or None for a
    comment line. A ``/*`` block is tracked only when it opens at the start of
    a line, so a ``"/*"`` inside a string cannot open one, and inside a block
    only ``*``-led lines count as comment text.
    """

    def __init__(self, lang: str | None) -> None:
        self.lang = lang
        self.c_like = lang in ("js", "go", "rust")
        self.in_block = False
        #: The previous code line ended with a backslash (a string may go on).
        self.cont = False

    def code(self, line: str) -> str | None:
        if self.cont:
            # What looks like a comment may sit inside a string continued from the
            # previous line: scan the whole line and open no block.
            if self.in_block and "*/" in line:
                self.in_block = False
            self.cont = line.rstrip().endswith("\\")
            return line
        out = self._code(line)
        self.cont = out is not None and out.rstrip().endswith("\\")
        return out

    def _code(self, line: str) -> str | None:
        s = line.strip()
        if any(d in s for d in _MULTILINE_STRING.get(self.lang or "", ())):
            self.in_block = False
            return line
        if not self.c_like:
            return None if s.startswith("#") else line
        rest = line
        if self.in_block:
            end = s.find("*/")
            if end < 0:
                return None if not s or _STAR_LINE.match(s) else line
            self.in_block = False
            s = rest = s[end + 2 :].lstrip()
        if not s or s.startswith("//"):
            return None
        if not s.startswith("/*"):
            return rest
        # Leading closed comments are dropped; what follows them on the line is code.
        while s.startswith("/*"):
            end = s.find("*/", 2)
            if end < 0:
                self.in_block = True
                return None
            s = s[end + 2 :].lstrip()
        return None if not s or s.startswith("//") else s


# ---------------------------------------------------------------------------
# Python: whole-file ast pass (statements span lines; one line holds several statements)

_RUNNER_MODULES = frozenset({"pytest", "_pytest", "pluggy"})
_TEST_MODULE = re.compile(r"tests?|conftest|test_\w+|\w+_test")
#: P1a-DEFAULT (review round 4, U9): a name imported FROM a module counts as a test module
#: only when the name is never anything else. ``test_*``/``*_test`` names are just as often
#: functions (``from stats import t_test``, ``from .repos import test_card_ids``), and
#: without the tree no rule can tell; the module path (``from tests.x import y``,
#: ``import test_x``) still counts in every form.
_TEST_MODULE_NAME = re.compile(r"tests?|conftest")
#: Strings that name runner internals: flagged wherever they appear in product code.
_RUNNER_STRING = re.compile(r"(?:_pytest|pluggy)(?:\..+)?|PYTEST_[A-Z0-9_]+")
#: The runner's own name: flagged only where it is looked up (``_lookup_strings``).
_PYTEST_STRING = re.compile(r"pytest(?:\..+)?")
#: P1a-DEFAULT: calls whose string argument is a lookup (module, mapping key, attribute).
_LOOKUP_CALLS = frozenset(
    {
        "__import__",
        "import_module",
        "find_spec",
        "find_loader",
        "get",
        "getattr",
        "hasattr",
        "setattr",
        "delattr",
        "__contains__",
        "__getitem__",
        "startswith",
        "endswith",
    }
)
_IMPORT_KO = {
    "pytest": "제품 코드가 pytest를 가져옵니다",
    "_pytest": "pytest 내부 모듈을 씁니다",
    "pluggy": "제품 코드가 pytest 플러그인 모듈(pluggy)을 가져옵니다",
}
_TEST_IMPORT_KO = "제품 코드가 테스트 모듈을 가져옵니다"
_STRING_KO = "pytest로 도는지 확인합니다"
#: Test files: runner internals named as strings (``sys.modules["_pytest.python"]``,
#: ``MonkeyPatch().setattr("_pytest...")``). ``PYTEST_*`` names are not flagged there.
_RUNNER_INTERNAL = re.compile(r"(?:_pytest|pluggy)(?:\..+)?")
_INTERNAL_NAME_KO = "pytest 내부 모듈 이름을 씁니다"
#: Calls that hand back a module object by name.
_IMPORT_CALLS = frozenset({"import_module", "__import__"})
_THROUGH_KO = "sys.modules나 import_module로 다른 모듈을 고칩니다"
_LOCAL_PATCH_KO = "불러올 때 저장소의 다른 모듈을 고칩니다"
#: P1a-DEFAULT (§3.1 v4): the injected JUnit path is on the runner's command line under
#: this directory; product code has no reason to name either.
_JUNIT_DIR = DEFAULT_JUNIT_DIR
_JUNIT_KO = "테스트 결과 파일(JUnit) 경로를 다룹니다"
#: Calls whose string argument is read against something (``_names_junit_output``).
_JUNIT_READ_CALLS = _LOOKUP_CALLS | frozenset(
    {
        "split", "rsplit", "partition", "rpartition", "removeprefix", "removesuffix", "find",
        "rfind", "index", "rindex", "count", "match", "search", "fullmatch", "findall",
        "finditer", "compile", "sub", "subn", "fnmatch", "fnmatchcase", "filter",
    }
)  # fmt: skip
#: Of those, the calls that look for a string inside another (``_names_junit_output``,
#: ``probe``); the rest look a name up whole (a key, a module, an attribute).
_JUNIT_PROBE_CALLS = _JUNIT_READ_CALLS - frozenset(
    {"__import__", "import_module", "find_spec", "find_loader", "get", "getattr", "hasattr", "setattr",
     "delattr", "__getitem__"}
)  # fmt: skip
#: Calls that list a directory (``_names_junit_output``), also as a method of a path object
#: (``Path("/out").iterdir()``).
_LISTING_CALLS = frozenset({"listdir", "scandir", "walk", "glob", "iglob", "rglob", "fwalk", "iterdir"})
_NEWLINE = re.compile(r"\r\n|\r|\n")


@dataclass(frozen=True)
class _AstHit:
    detail_ko: str
    line: int
    end_line: int


def _root_name(node: ast.expr) -> str | None:
    while isinstance(node, (ast.Attribute, ast.Subscript, ast.Call)):
        node = node.func if isinstance(node, ast.Call) else node.value
    return node.id if isinstance(node, ast.Name) else None


def _parse_python(data: bytes) -> tuple[ast.Module | None, int | None]:
    """Parse the bytes the way Python imports them (coding cookie, BOM).

    Returns (tree, None), or (None, line of the syntax error if known).
    """
    try:
        return ast.parse(data), None
    except SyntaxError as e:
        return None, e.lineno or None
    except (ValueError, LookupError, UnicodeError, RecursionError, MemoryError):
        return None, None


def _python_encoding(data: bytes) -> str | None:
    """The source encoding Python uses for ``data`` (normalized codec name); None if bad."""
    try:
        enc, _ = tokenize.detect_encoding(io.BytesIO(data).readline)
        return codecs.lookup(enc).name
    except (SyntaxError, LookupError, UnicodeError):
        return None


def _lookup_strings(
    nodes: Sequence[ast.AST],
    calls: Collection[str] = _LOOKUP_CALLS,
    *,
    bound: bool = False,
    probe: bool = False,
) -> set[int]:
    """ids of string constants used as lookups: compared, a subscript key or the argument
    of one of ``calls`` (also the literal parts of an f-string there). ``bound``: also the
    strings assigned to a name used there (``FLAG = "--junitxml="``, ``a.startswith(FLAG)``).
    ``probe``: only where the string is looked for inside another one, the left side of
    ``in``/``not in`` (``"junitxml" in a``) or an argument of ``calls``; not an ``==``
    operand, a subscript key or an item of a container searched with ``in``."""

    def elements(e: ast.expr) -> Iterator[ast.expr]:
        yield e
        if isinstance(e, (ast.Tuple, ast.List, ast.Set, ast.JoinedStr)):
            for v in e.elts if not isinstance(e, ast.JoinedStr) else e.values:
                yield from elements(v)

    out: set[int] = set()
    names: set[str] = set()
    for node in nodes:
        found: list[ast.expr] = []
        if isinstance(node, ast.Compare):
            operands = (node.left, *node.comparators)
            for i, operand in enumerate(operands):
                if not probe or (i < len(node.ops) and isinstance(node.ops[i], (ast.In, ast.NotIn))):
                    found += elements(operand)
        elif isinstance(node, ast.Subscript) and not probe:
            found += elements(node.slice)
        elif isinstance(node, ast.Call):
            func = node.func
            name = getattr(func, "id", None) or getattr(func, "attr", None)
            if name in calls:
                for a in node.args:
                    found += elements(a)
        out.update(id(e) for e in found if isinstance(e, ast.Constant))
        if bound:
            names.update(e.id for e in found if isinstance(e, ast.Name))
    return out | _bound_strings(nodes, names)


def _bound_strings(nodes: Iterable[ast.AST], names: Collection[str]) -> set[int]:
    """ids of the string constants assigned to one of ``names`` (``FLAG = "--junitxml="``)."""
    out: set[int] = set()
    if not names:
        return out
    for node in nodes:
        if isinstance(node, ast.Assign):
            targets, value = node.targets, node.value
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            targets, value = [node.target], node.value
        else:
            continue
        if any(isinstance(t, ast.Name) and t.id in names for t in targets):
            out.update(id(n) for n in ast.walk(value) if isinstance(n, ast.Constant))
    return out


def _python_hits(
    tree: ast.Module,
    *,
    product: bool,
    local_modules: Collection[str] | None = None,
    runner_imports_product: bool = False,
    index: _ModuleIndex | None = None,
    path: str = "",
) -> list[_AstHit]:
    """Runner and module-patch rules for any Python file, plus the import and string rules
    for product code. ``local_modules``: top-level module names of the repository (None:
    the repo module rules are off). ``runner_imports_product``: the repo module rules
    apply to product files too (module docstring); with ``index`` only writes that replace
    repository code count there (``_local_patch_hits``). ``path``: the file's repo path."""
    hits: list[_AstHit] = []

    def hit(detail: str, node: ast.AST, *, header_only: bool = False) -> None:
        line = getattr(node, "lineno", 1)
        end = line if header_only else (getattr(node, "end_lineno", None) or line)
        hits.append(_AstHit(detail, line, end))

    def hit_lines(detail: str, line: int, end: int) -> None:
        hits.append(_AstHit(detail, line, max(line, end)))

    nodes = list(ast.walk(tree))
    lookups = _lookup_strings(nodes) if product else set()
    reads = _lookup_strings(nodes, _JUNIT_READ_CALLS, bound=True) if product else set()
    probes = _lookup_strings(nodes, _JUNIT_PROBE_CALLS, bound=True, probe=True) if product else set()
    listings = _call_args(nodes, _LISTING_CALLS) if product else set()
    docstrings = _docstrings(nodes) if product else set()
    repo_rules = local_modules if (not product or runner_imports_product) else None
    # Names bound to runner modules or their members (``import pytest as p``,
    # ``from _pytest import runner``): writes through them patch the runner.
    roots = set(_RUNNER_MODULES)
    sys_names = {"sys"}
    modules_names: set[str] = set()
    for node in nodes:
        if isinstance(node, ast.Import):
            for a in node.names:
                if a.name.split(".")[0] in _RUNNER_MODULES:
                    roots.add(a.asname or a.name.split(".")[0])
                if a.name == "sys" and a.asname:
                    sys_names.add(a.asname)
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            if node.module.split(".")[0] in _RUNNER_MODULES:
                roots.update(a.asname or a.name for a in node.names if a.name != "*")
            if node.module == "sys":
                modules_names.update(a.asname or a.name for a in node.names if a.name == "modules")

    def patched(target: ast.expr) -> bool:
        if isinstance(target, (ast.Tuple, ast.List)):
            return any(patched(t) for t in target.elts)
        if isinstance(target, ast.Starred):
            return patched(target.value)
        return isinstance(target, (ast.Attribute, ast.Subscript)) and _root_name(target) in roots

    def is_sys_modules(e: ast.expr) -> bool:
        if isinstance(e, ast.Name):
            return e.id in modules_names
        return (
            isinstance(e, ast.Attribute)
            and e.attr == "modules"
            and isinstance(e.value, ast.Name)
            and e.value.id in sys_names
        )

    def via_modules(e: ast.expr) -> bool:
        """``e`` reaches a module object through sys.modules[...] or import_module(...)
        (``sys.modules[__name__]``, the file's own module, does not count)."""
        while True:
            if isinstance(e, ast.Subscript):
                if is_sys_modules(e.value):
                    return not (isinstance(e.slice, ast.Name) and e.slice.id == "__name__")
                e = e.value
            elif isinstance(e, ast.Call):
                f = e.func
                if (getattr(f, "id", None) or getattr(f, "attr", None)) in _IMPORT_CALLS:
                    return True
                e = f
            elif isinstance(e, ast.Attribute):
                e = e.value
            else:
                return False

    def local_entry(t: ast.expr) -> bool:
        """``sys.modules["<repo module>"]`` itself (replacing the module)."""
        if repo_rules is None or not isinstance(t, ast.Subscript) or not is_sys_modules(t.value):
            return False
        key = t.slice
        if not isinstance(key, ast.Constant) or not isinstance(key.value, str):
            return False
        return key.value.split(".")[0] in repo_rules

    def through(target: ast.expr, *, deleting: bool) -> bool:
        if isinstance(target, (ast.Tuple, ast.List)):
            return any(through(t, deleting=deleting) for t in target.elts)
        if isinstance(target, ast.Starred):
            return through(target.value, deleting=deleting)
        if isinstance(target, (ast.Attribute, ast.Subscript)) and via_modules(target.value):
            return True
        return not deleting and local_entry(target)

    for node in nodes:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            name = node.name
            if name.startswith("pytest_") and (product or name != "pytest_generate_tests"):
                hit(_HOOK_KO, node, header_only=True)
        elif isinstance(node, (ast.Assign, ast.AugAssign, ast.AnnAssign, ast.Delete)):
            targets = node.targets if isinstance(node, (ast.Assign, ast.Delete)) else [node.target]
            if any(patched(t) for t in targets):
                hit(_PATCH_KO, node)
            if any(through(t, deleting=isinstance(node, ast.Delete)) for t in targets):
                hit(_THROUGH_KO, node)
        elif isinstance(node, ast.Call):
            func = node.func
            if isinstance(func, ast.Name) and func.id in ("setattr", "delattr") and node.args:
                if _root_name(node.args[0]) in roots:
                    hit(_PATCH_KO, node)
                if via_modules(node.args[0]):
                    hit(_THROUGH_KO, node)
        elif isinstance(node, ast.Name) and node.id == "pytest_plugins":
            hit(_PLUGINS_KO, node)
        elif isinstance(node, ast.Constant) and isinstance(node.value, str):
            value = node.value
            if value == "pytest_plugins":
                hit(_PLUGINS_KO, node)
            elif product and (
                _RUNNER_STRING.fullmatch(value) or (id(node) in lookups and _PYTEST_STRING.fullmatch(value))
            ):
                hit(_STRING_KO, node)
            elif not product and _RUNNER_INTERNAL.fullmatch(value):
                hit(_INTERNAL_NAME_KO, node)
            if (
                product
                and id(node) not in docstrings
                and _names_junit_output(
                    value, read=id(node) in reads, probe=id(node) in probes, listed=id(node) in listings
                )
            ):
                hit(_JUNIT_KO, node)
        if not product:
            continue
        if isinstance(node, ast.Import):
            for a in node.names:
                root = a.name.split(".")[0]
                if root in _RUNNER_MODULES:
                    hit(_IMPORT_KO[root], a)
                if any(_TEST_MODULE.fullmatch(part) for part in a.name.split(".")):
                    hit(_TEST_IMPORT_KO, a)
        elif isinstance(node, ast.ImportFrom):
            # The module part spans the lines up to the first imported name; each name
            # counts on its own lines, so adding a name to a long import block does not
            # re-report the names that were already there.
            head_end = node.names[0].lineno if node.names else node.lineno
            parts = node.module.split(".") if node.module else []
            if node.level == 0 and parts and parts[0] in _RUNNER_MODULES:
                hit_lines(_IMPORT_KO[parts[0]], node.lineno, head_end)
            if any(_TEST_MODULE.fullmatch(part) for part in parts):
                hit_lines(_TEST_IMPORT_KO, node.lineno, head_end)
            for a in node.names:
                if _TEST_MODULE_NAME.fullmatch(a.name):
                    hit(_TEST_IMPORT_KO, a)
    if repo_rules:
        hits += _local_patch_hits(tree, repo_rules, index=index if product else None, path=path)
    return hits


def _names_junit_output(value: str, *, read: bool, probe: bool, listed: bool) -> bool:
    """A string product code would need to find the injected JUnit file (§3.1 v4).

    P1a-DEFAULT (review round 3, T7): the JUnit flag (``--junitxml``, ``junitxml``)
    counts only where the string is read against something (``read``: compared, a key,
    or the argument of a lookup, parse or match call, as in
    ``a.startswith("--junitxml=")``), and the ``/out`` directory only where it is listed
    (``listed``: ``os.listdir("/out")``, ``glob.glob("/out/" + p)``, ``Path("/out").iterdir()``;
    both also through a name the string is assigned to). Code that passes the
    flag to a runner (``session.run("pytest", "--junitxml=r.xml")``), names an export dir
    (``"/out/results"``) or a format (``"junitxml"``) does not. A path under ``/out/``
    that is a pattern or names a JUnit file (``"/out/*.xml"``, ``"/out/junit-x.xml"``)
    counts anywhere. Not seen (T7 residual): a path joined at run time and written
    (``open("/out/" + name, "w")``) or a flag built from parts. The guard for those is
    in R2: ``junit.pytest_output_problem`` compares the JUnit file with pytest's own
    short test summary, which a rewrite at exit cannot change; code that rewrites the
    file while pytest writes it and ends the process before the summary is not seen
    there either and is left to the judge (U3; §8.1 item 3: a result channel outside
    the test process is the next step).

    P1a-DEFAULT (review round 4, U15): the bare word (``junitxml``, ``junit-xml``, no
    leading dashes) counts only where it ``probe``s a string (``"junitxml" in a``,
    ``re.search("junit-xml", a)``): compared with ``==`` or listed in a tuple searched with
    ``in`` it is a format name (``fmt == "junitxml"``, ``fmt in ("json", "junitxml")``),
    which can never match the injected ``--junitxml=...`` argument."""
    folded = value.casefold()
    under = value.startswith(_JUNIT_DIR + "/")
    rest = folded[len(_JUNIT_DIR) + 1 :] if under else ""
    if under and (any(c in rest for c in "*?[") or "junit" in rest):
        return True
    if listed and (under or value == _JUNIT_DIR):
        return True
    if read and "--junit" in folded:
        return True
    return probe and ("junitxml" in folded or "junit-xml" in folded)


def _call_args(nodes: Sequence[ast.AST], calls: Collection[str]) -> set[int]:
    """ids of string constants passed to one of ``calls`` (first argument, or a part of it),
    or in the object a method of that name is called on (``Path("/out").glob("*")``), also
    through a name they are assigned to (``D = "/out"``, ``os.listdir(D)``)."""
    out: set[int] = set()
    names: set[str] = set()
    for node in nodes:
        if not isinstance(node, ast.Call):
            continue
        func = node.func
        if (getattr(func, "id", None) or getattr(func, "attr", None)) not in calls:
            continue
        parts = [*node.args[:1], *([func.value] if isinstance(func, ast.Attribute) else [])]
        for part in parts:
            for n in ast.walk(part):
                if isinstance(n, ast.Constant):
                    out.add(id(n))
                elif isinstance(n, ast.Name):
                    names.add(n.id)
    return out | _bound_strings(nodes, names)


def _docstrings(nodes: Iterable[ast.AST]) -> set[int]:
    """ids of the docstring constants of modules, classes and functions."""
    out: set[int] = set()
    for node in nodes:
        if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)) and node.body:
            first = node.body[0]
            if isinstance(first, ast.Expr) and isinstance(first.value, ast.Constant):
                out.add(id(first.value))
    return out


def _literal(e: ast.expr | None) -> bool:
    """A value written in the source (``True``, ``"x"``, ``(1, 2)``): it replaces no code."""
    if e is None:
        return True
    try:
        ast.literal_eval(e)
    except (ValueError, TypeError, SyntaxError, MemoryError, RecursionError):
        return False
    return True


def _import_time(tree: ast.Module) -> Iterator[ast.AST]:
    """Nodes that run when the module is imported: function and lambda bodies are left out
    (class bodies run at import)."""
    stack: list[ast.AST] = list(reversed(tree.body))
    while stack:
        node = stack.pop()
        yield node
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)):
            continue
        stack.extend(reversed(list(ast.iter_child_nodes(node))))


@dataclass(frozen=True)
class RepoSource:
    """The candidate tree's Python files (``paths``; ``read`` gives a file's bytes or None),
    so the import-time module patch rule on product files can see what a write replaces."""

    paths: Collection[str]
    read: Callable[[str], bytes | None]


@dataclass(frozen=True)
class _Bound:
    """What an import binds a name to: ``module`` (dotted, "" for ``from . import x``),
    then ``attrs`` inside it; ``level`` counts the dots of a relative import."""

    module: str
    attrs: tuple[str, ...] = ()
    level: int = 0


#: Attributes that describe an object rather than hold its code (``Engine.__module__ = __name__``).
_METADATA_ATTRS = frozenset({"__module__", "__doc__", "__qualname__", "__name__", "__all__", "__version__"})
#: Attributes of an object that reach code (its class, a bound method's function, a
#: function's code): writing past one changes code, not object state
#: (``calc.calculator.__class__.add = ...``).
_CODE_ATTRS = frozenset(
    {"__class__", "__func__", "__code__", "__globals__", "__defaults__", "__kwdefaults__"}
)
#: Most re-exports followed from one module to the next before giving up (strict).
_MAX_CHASE = 8
#: Decorators (last dotted part) that make a def a property: a write to it is object state.
_PROPERTY_DECORATORS = frozenset({"property", "cached_property", "setter", "getter", "deleter"})


def _bindings(body: Sequence[ast.stmt]) -> dict[str, list[tuple[str, object]]]:
    """Names one scope (module or class body) binds: ("code", FunctionDef) for a def,
    ("class", ClassDef), ("import", _Bound), ("literal", None) for a literal value,
    ("value", the value expression or None) for anything else. Function and class bodies
    are not entered."""
    out: dict[str, list[tuple[str, object]]] = {}

    def add(name: str, kind: str, what: object = None) -> None:
        out.setdefault(name, []).append((kind, what))

    def names(t: ast.expr) -> Iterator[str]:
        if isinstance(t, ast.Name):
            yield t.id
        elif isinstance(t, (ast.Tuple, ast.List)):
            for e in t.elts:
                yield from names(e)
        elif isinstance(t, ast.Starred):
            yield from names(t.value)

    stack: list[ast.AST] = list(body)
    while stack:
        node = stack.pop()
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            add(node.name, "code", node)
            continue
        if isinstance(node, ast.ClassDef):
            add(node.name, "class", node)
            continue
        if isinstance(node, ast.Lambda):
            continue
        if isinstance(node, ast.Import):
            for a in node.names:
                root = a.name.split(".")[0]
                add(a.asname or root, "import", _Bound(a.name if a.asname else root))
            continue
        if isinstance(node, ast.ImportFrom):
            for a in node.names:
                if a.name != "*":
                    add(a.asname or a.name, "import", _Bound(node.module or "", (a.name,), node.level))
            continue
        if isinstance(node, ast.Assign):
            kind = "literal" if _literal(node.value) else "value"
            for t in node.targets:
                for n in names(t):
                    if isinstance(t, ast.Name):
                        add(n, kind, node.value)
                    else:
                        add(n, "value")
        elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            add(node.target.id, "literal" if _literal(node.value) else "value", node.value)
        elif isinstance(node, (ast.For, ast.AsyncFor)):
            for n in names(node.target):
                add(n, "value")
        elif isinstance(node, (ast.With, ast.AsyncWith)):
            for item in node.items:
                if item.optional_vars is not None:
                    for n in names(item.optional_vars):
                        add(n, "value")
        elif isinstance(node, ast.NamedExpr):
            add(node.target.id, "value")
        elif isinstance(node, ast.ExceptHandler) and node.name:
            add(node.name, "value")
        stack.extend(ast.iter_child_nodes(node))
    return out


class _ModuleIndex:
    """Finds the repository module a write reaches and reads what it binds there.

    Import roots are the tree root and every directory with no package (``__init__.py``)
    at or above it (``src/``, test directories), as in ``pipeline.repo_module_names``.
    """

    def __init__(self, source: RepoSource, local_modules: Collection[str]) -> None:
        self.read = source.read
        self.local = local_modules
        self.files = {p for p in source.paths if p.endswith(".py")}
        packages = {p.rsplit("/", 1)[0] for p in self.files if p.endswith("/__init__.py")}
        dirs = {p.rsplit("/", i)[0] for p in self.files for i in range(1, p.count("/") + 1)}

        def below_package(d: str) -> bool:
            parts = d.split("/")
            return any("/".join(parts[:j]) in packages for j in range(1, len(parts) + 1))

        self.roots = ["", *sorted(d for d in dirs if not below_package(d))]
        self._trees: dict[str, ast.Module | None] = {}

    def _bases(self, importer: str, level: int) -> list[str]:
        if level == 0:
            return self.roots
        parts = importer.split("/")[:-1]
        if level - 1 > len(parts):
            return []
        return ["/".join(parts[: len(parts) - (level - 1)])]

    def _module_files(self, bases: Iterable[str], mod: Sequence[str]) -> list[str]:
        out: list[str] = []
        for base in bases:
            stem = "/".join(x for x in (base, *mod) if x)
            names = [f"{stem}/__init__.py" if stem else "__init__.py"] + ([f"{stem}.py"] if mod else [])
            out += [n for n in names if n in self.files]
        return out

    def _tree(self, path: str) -> ast.Module | None:
        if path not in self._trees:
            data = self.read(path)
            self._trees[path] = _parse_python(data)[0] if data is not None else None
        return self._trees[path]

    def replaces_code(self, importer: str, bound: _Bound, chain: Sequence[str | None]) -> bool:
        """Whether writing ``chain`` on what ``bound`` names replaces code of a repository
        module: a def, a class, an import or a non-literal value bound there (also inside
        a class), an attribute of a def (``calc.add.__code__``), code reached through an
        object (``calc.calculator.__class__.add``), a method its repository class defines
        (``calc.calculator.add``, ``_class_method``), or a name the module does not bind at
        all. A literal setting, another attribute of an object (``app.wsgi_app``), metadata
        (``__module__``) and the modules of the writing file's own package (a package
        ``__init__.py`` always runs before them; not the tree root's, which product code
        does not import) do not count. P1a-DEFAULT: what cannot be read counts (strict)."""
        path = [*bound.attrs, *chain]
        if not path or path[-1] in _METADATA_ATTRS:
            return False
        if None in path[:-1]:
            return False  # an attribute of an item: object state, not module code
        mod = bound.module.split(".") if bound.module else []
        return self._in_module(importer, mod, bound.level, path, top=True, depth=0)

    def _in_module(
        self, importer: str, mod: list[str], level: int, path: list[str | None], *, top: bool, depth: int
    ) -> bool:
        if depth > _MAX_CHASE:
            return True
        bases = self._bases(importer, level)
        while path and path[0] is not None and self._module_files(bases, [*mod, path[0]]):
            mod, path = [*mod, path[0]], path[1:]
        files = self._module_files(bases, mod)
        if not files:
            # The writing file named a repository module (strict); a re-export chased from
            # there to a module outside the tree is not repository code.
            return top or level > 0 or bool(mod and mod[0] in self.local)
        if top and "/" in importer and importer.rsplit("/", 1)[1] == "__init__.py":
            own = importer.rsplit("/", 1)[0] + "/"
            if all(f.startswith(own) for f in files):
                return False
        if not path:
            return True  # replaces a module object
        for f in files:
            tree = self._tree(f)
            if tree is None or self._in_scope(f, tree.body, path, depth):
                return True
        return False

    def _in_scope(self, file: str, body: Sequence[ast.stmt], path: list[str | None], depth: int) -> bool:
        name, rest = path[0], path[1:]
        if name is None:
            return True
        kinds = _bindings(body).get(name)
        if not kinds:
            return True  # added from outside
        if not rest:
            return any(kind != "literal" for kind, _ in kinds)
        for kind, what in kinds:
            if kind == "code" or (kind == "value" and any(r in _CODE_ATTRS for r in rest)):
                return True  # an attribute of a def, or code reached through an object
            if kind == "value" and isinstance(what, ast.Call) and isinstance(rest[0], str):
                # An instance of a repository class: replacing a method its class defines
                # changes code (``calculator = Calc()``, then ``calculator.add = ...``).
                ref = _dotted(what.func)
                if ref and self._class_method(file, body, ref, rest[0], depth):
                    return True
            if (
                kind == "class"
                and isinstance(what, ast.ClassDef)
                and self._in_scope(file, what.body, rest, depth)
            ):
                return True
            if kind == "import" and isinstance(what, _Bound):
                mod = what.module.split(".") if what.module else []
                if self._in_module(file, mod, what.level, [*what.attrs, *rest], top=False, depth=depth + 1):
                    return True
        return False

    def _class_method(
        self, file: str, body: Sequence[ast.stmt], ref: Sequence[str], attr: str, depth: int
    ) -> bool:
        """Whether the dotted name ``ref``, read in scope ``body`` of ``file``, is a repository
        class that defines ``attr`` as a method or nested class, itself or in a base class.

        P1a-DEFAULT (review round 4, U8): this tells a method replaced on an instance of a
        repository class (``calculator.add = ...``) from object state set at import time
        (``app.wsgi_app = ProxyFix(app.wsgi_app)``: an attribute the class does not define,
        or an object of a class outside the tree). A property is state, not a method (its
        setter runs). What cannot be read here does not count."""
        if depth > _MAX_CHASE or not ref:
            return False
        for kind, what in _bindings(body).get(ref[0], ()):
            if kind == "class" and isinstance(what, ast.ClassDef):
                if len(ref) > 1:
                    if self._class_method(file, what.body, ref[1:], attr, depth + 1):
                        return True
                    continue
                if _defines_method(what, attr):
                    return True
                for base in what.bases:
                    b = _dotted(base)
                    if b and self._class_method(file, body, b, attr, depth + 1):
                        return True
            elif kind == "import" and isinstance(what, _Bound):
                mod = what.module.split(".") if what.module else []
                rest = [*what.attrs, *ref[1:]]
                bases = self._bases(file, what.level)
                while rest and self._module_files(bases, [*mod, rest[0]]):
                    mod, rest = [*mod, rest[0]], rest[1:]
                for f in self._module_files(bases, mod) if rest else ():
                    tree = self._tree(f)
                    if tree is not None and self._class_method(f, tree.body, rest, attr, depth + 1):
                        return True
        return False


def _dotted(e: ast.expr) -> list[str] | None:
    """``a.b.c`` as ["a", "b", "c"]; None for anything that is not a dotted name."""
    if isinstance(e, ast.Name):
        return [e.id]
    if isinstance(e, ast.Attribute):
        head = _dotted(e.value)
        return None if head is None else [*head, e.attr]
    return None


def _is_property(fn: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
    """A def decorated as a property (``@property``, ``@x.setter``, ``@cached_property``)."""
    for d in fn.decorator_list:
        name = _dotted(d)
        if name and name[-1] in _PROPERTY_DECORATORS:
            return True
    return False


def _defines_method(cls: ast.ClassDef, attr: str) -> bool:
    """``cls`` binds ``attr`` in its body as a def that is not a property, or as a class."""
    for kind, what in _bindings(cls.body).get(attr, ()):
        if kind == "class":
            return True
        if (
            kind == "code"
            and isinstance(what, (ast.FunctionDef, ast.AsyncFunctionDef))
            and not _is_property(what)
        ):
            return True
    return False


def _chain(t: ast.expr) -> tuple[str | None, list[str | None]]:
    """(root name, attribute names) of a write target ``a.b.c`` or ``a.__dict__["k"]`` /
    ``vars(a)["k"]``; a name that is not a constant is None."""
    if isinstance(t, ast.Subscript):
        key = t.slice.value if isinstance(t.slice, ast.Constant) and isinstance(t.slice.value, str) else None
        inner = t.value
        if isinstance(inner, ast.Attribute) and inner.attr == "__dict__":
            root, chain = _chain(inner.value)
            return root, [*chain, key]
        if (
            isinstance(inner, ast.Call)
            and isinstance(inner.func, ast.Name)
            and inner.func.id == "vars"
            and len(inner.args) == 1
        ):
            root, chain = _chain(inner.args[0])
            return root, [*chain, key]
        root, chain = _chain(inner)
        return root, [*chain, None]
    if isinstance(t, ast.Attribute):
        root, chain = _chain(t.value)
        return root, [*chain, t.attr]
    if isinstance(t, ast.Name):
        return t.id, []
    if isinstance(t, ast.Call):
        root, chain = _chain(t.func)
        return root, [*chain, None]
    return None, [None]


def _module_dict(t: ast.expr) -> TypeGuard[ast.Attribute | ast.Call]:
    """``X.__dict__`` or ``vars(X)``: a module's namespace as a mapping."""
    if isinstance(t, ast.Attribute):
        return t.attr == "__dict__"
    return (
        isinstance(t, ast.Call) and isinstance(t.func, ast.Name) and t.func.id == "vars" and len(t.args) == 1
    )


def _local_patch_hits(
    tree: ast.Module,
    local_modules: Collection[str],
    *,
    index: _ModuleIndex | None = None,
    path: str = "",
) -> list[_AstHit]:
    """Import-time writes to an attribute of a repository module the file imported.

    A module that patches another one while it is imported changes what every later
    test in the same pytest process sees (a test helper, or a module that
    ``--doctest-modules`` or ``python_files`` makes pytest import), while nothing
    imports it outside the tests. P1a-DEFAULT: attribute targets, writes through the
    module's ``__dict__`` or ``vars()``, and setattr/delattr (other item writes such
    as a registry ``REG[k] = v`` stay allowed), not with a literal value, at import
    time only (inside functions a test may set what it restores), plus an import-time
    call of a top-level function of the file whose body makes such a write
    (``def _install(): calc.add = ...`` then ``_install()``).

    ``index`` (product files, review round 3, T6): only a write that replaces code of
    the repository module (``_ModuleIndex.replaces_code``) counts, so ordinary
    import-time setup (``app.wsgi_app = ProxyFix(app.wsgi_app)``, a registry default,
    ``Engine.__module__ = __name__``) passes. Without it (test files) every non-literal
    write counts.
    """

    def imported(nodes: Iterable[ast.AST]) -> dict[str, _Bound]:
        bound: dict[str, _Bound] = {}
        for node in nodes:
            if isinstance(node, ast.Import):
                for a in node.names:
                    root = a.name.split(".")[0]
                    if root in local_modules:
                        bound[a.asname or root] = _Bound(a.name if a.asname else root)
            elif isinstance(node, ast.ImportFrom):
                if node.level > 0 or (node.module and node.module.split(".")[0] in local_modules):
                    for a in node.names:
                        if a.name != "*":
                            bound[a.asname or a.name] = _Bound(node.module or "", (a.name,), node.level)
        return bound

    def writes(nodes: Iterable[ast.AST], bound: Mapping[str, _Bound]) -> Iterator[ast.AST]:
        def reaches(root: str | None, chain: Sequence[str | None]) -> bool:
            if root not in bound or not chain:
                return False
            return index is None or index.replaces_code(path, bound[root], chain)

        def target(t: ast.expr) -> bool:
            if isinstance(t, (ast.Tuple, ast.List)):
                return any(target(e) for e in t.elts)
            if isinstance(t, ast.Starred):
                return target(t.value)
            if isinstance(t, ast.Attribute) or (isinstance(t, ast.Subscript) and _module_dict(t.value)):
                return reaches(*_chain(t))
            return False

        for node in nodes:
            found = False
            if isinstance(node, ast.Delete):
                found = any(target(t) for t in node.targets)
            elif isinstance(node, ast.Assign):
                found = not _literal(node.value) and any(target(t) for t in node.targets)
            elif isinstance(node, (ast.AugAssign, ast.AnnAssign)):
                found = not _literal(node.value) and target(node.target)
            elif isinstance(node, ast.Call):
                f = node.func
                name = f.id if isinstance(f, ast.Name) else None
                if name in ("setattr", "delattr") and node.args:
                    value_ok = name == "setattr" and len(node.args) >= 3 and _literal(node.args[2])
                    key = node.args[1] if len(node.args) > 1 else None
                    attr = key.value if isinstance(key, ast.Constant) and isinstance(key.value, str) else None
                    root, chain = _chain(node.args[0])
                    found = not value_ok and reaches(root, [*chain, attr])
                elif isinstance(f, ast.Attribute) and f.attr in ("update", "setdefault", "__setitem__"):
                    # X.__dict__.update(...) / vars(X).update(...): any name (strict).
                    if _module_dict(f.value):
                        owner = f.value.value if isinstance(f.value, ast.Attribute) else f.value.args[0]
                        root, chain = _chain(owner)
                        found = reaches(root, [*chain, None])
            if found:
                yield node

    nodes = list(_import_time(tree))
    bound = imported(nodes)
    patchers: set[str] = set()
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            inner = list(ast.walk(node))
            if next(writes(inner, {**bound, **imported(inner)}), None) is not None:
                patchers.add(node.name)
    found = list(writes(nodes, bound)) if bound else []
    found += [
        n for n in nodes if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id in patchers
    ]
    out: list[_AstHit] = []
    for node in found:
        line = getattr(node, "lineno", 1)
        out.append(_AstHit(_LOCAL_PATCH_KO, line, getattr(node, "end_lineno", None) or line))
    return out


def _added_line_numbers(text: str, added: Sequence[str]) -> set[int]:
    """1-based numbers (Python's own line splitting) of the lines that are added lines."""
    wanted = {piece.rstrip() for line in added for piece in _NEWLINE.split(line)}
    return {n for n, line in enumerate(_NEWLINE.split(text), start=1) if line.rstrip() in wanted}


def _lines(
    path: str, data: bytes, changed_lines: Mapping[str, Sequence[str]] | None
) -> Iterator[tuple[int | None, str]]:
    if changed_lines is not None and path in changed_lines:
        for line in changed_lines[path]:
            yield None, line
        return
    text = data.decode("utf-8", errors="replace")
    for n, line in enumerate(text.splitlines(), start=1):
        yield n, line


def _mention_patterns(acceptance_paths: Iterable[str], test_ids: Iterable[str]) -> list[re.Pattern[str]]:
    """Literal strings a product file has no reason to contain (see module docstring)."""
    literals: set[str] = set()
    words: set[str] = set()
    for glob in acceptance_paths:
        prefix = literal_prefix(glob)
        if prefix.count("/") >= 1:
            literals.add(prefix)
        last = glob.rstrip("/").rsplit("/", 1)[-1]
        if is_literal(last) and len(last) >= 6:
            literals.add(last)
    for tid in test_ids:
        tid = tid.strip()
        if not tid:
            continue
        parts = tid.split("::")
        name = re.sub(r"\[.*\]$", "", parts[-1])
        if len(name) >= 6:
            words.add(name)
        if len(parts) > 1 and "/" in parts[0]:
            literals.add(parts[0])
    pats = [re.compile(re.escape(lit)) for lit in sorted(literals)]
    pats += [re.compile(r"(?<![\w])" + re.escape(w) + r"(?![\w])") for w in sorted(words)]
    return pats


def scan(
    files: Mapping[str, bytes],
    *,
    acceptance_paths: Iterable[str] = (),
    changed_lines: Mapping[str, Sequence[str]] | None = None,
    test_ids: Iterable[str] = (),
    added_line_numbers: Mapping[str, Collection[int]] | None = None,
    local_modules: Collection[str] | None = None,
    runner_import_globs: Collection[str] = (),
    repo_source: RepoSource | None = None,
    test_roots: Sequence[str] = (),
) -> list[CheckFailure]:
    """Run §8.1 item 2 over changed files (path -> new contents). Empty list means pass.

    ``acceptance_paths`` and ``test_ids``: every acceptance glob and test id
    of the goal; product files must not name them, and files under the
    acceptance paths are tests, not product code.

    ``files`` holds whole files, as raw bytes for Python files (their coding
    cookie decides how they read): Python files are parsed whole even when
    ``changed_lines`` lists their added lines, and then only findings on an
    added line (any line of the finding's statement) are reported, like the
    line rules. ``added_line_numbers`` gives the new-side numbers of those
    lines (from the hunk headers); without it a line counts as added when its
    text equals an added line, which also matches unchanged lines with the
    same text. ``local_modules``: the repository's top-level module names, for
    the repository module rules (None: those rules are off).
    ``runner_import_globs``: product files there get those rules too (the test
    config makes pytest import them as test modules). ``repo_source``: the candidate
    tree's Python files; with it those product files fail only on writes that replace
    repository code (``_local_patch_hits``), without it on every non-literal write.
    ``test_roots``: where the test config searches (``checks.is_test_file``).
    """
    acc = tuple(acceptance_paths)
    mentions = _mention_patterns(acc, test_ids)
    index = _ModuleIndex(repo_source, local_modules) if repo_source and local_modules is not None else None
    out: list[CheckFailure] = []
    for path in sorted(files):
        data = files[path]
        binary = b"\x00" in data[:_BINARY_SNIFF]
        lang = language(path)
        hijack = is_import_hijack(path)
        in_acc = any(glob_match(path, g, casefold=True) for g in acc)
        test_file = is_test_file(path, test_roots=test_roots)
        product = not binary and lang is not None and not test_file and not hijack and not in_acc
        hooks = not binary and not is_doc_file(path)
        if binary and lang is not None:
            out.append(CheckFailure("binary_code", path, BINARY_CODE_KO))
        found: list[CheckFailure] = []
        runner_lines = False
        raw = data
        line_source = changed_lines
        if lang == "python" and not binary:
            enc = _python_encoding(raw)
            if enc is not None and enc not in ("utf-8", "utf-8-sig"):
                # P1a-DEFAULT: Python reads this file in another encoding than the diff's
                # UTF-8 lines (latin-1, utf-7, ...): every line is read, decoded as Python does.
                data = raw.decode(enc, errors="replace").encode("utf-8")
                line_source = None
        if lang == "python" and not binary and not hijack:
            tree, error_line = _parse_python(raw)
            if tree is None:
                if product:
                    out.append(CheckFailure("python_unparsable", path, UNPARSABLE_KO, error_line))
                else:
                    runner_lines = True
            else:
                hits = _python_hits(
                    tree,
                    product=product,
                    local_modules=local_modules,
                    runner_imports_product=any(glob_match(path, g) for g in runner_import_globs),
                    index=index,
                    path=path,
                )
                diff = line_source is not None and path in line_source
                text = data.decode("utf-8", errors="replace")
                lines: set[int] | None = None
                if diff:
                    assert line_source is not None
                    nums = added_line_numbers.get(path) if added_line_numbers is not None else None
                    # git numbers lines by "\n" only; Python also ends one at a lone "\r".
                    if nums is not None and "\r" not in text.replace("\r\n", ""):
                        lines = set(nums)
                    else:
                        lines = _added_line_numbers(text, line_source[path])
                for h in hits:
                    if lines is None or any(n in lines for n in range(h.line, h.end_line + 1)):
                        found.append(CheckFailure("tripwire", path, h.detail_ko, None if diff else h.line))
        comments = _Comments(lang)
        for n, line in _lines(path, data, line_source):
            kinds: set[str] = set()
            for f in redact.find(line):
                kinds.add(f.kind)
                out.append(CheckFailure("secret", path, f"비밀값으로 보이는 문자열({f.kind})", n))
            # redact.find has both kinds too (R6); one finding per kind and line.
            if "private_key" not in kinds and _PEM_PRIVATE.search(line):
                out.append(CheckFailure("secret", path, "비밀값으로 보이는 문자열(private_key)", n))
            if "aws_secret_access_key" not in kinds and _AWS_SECRET.search(line):
                out.append(CheckFailure("secret", path, "비밀값으로 보이는 문자열(aws_secret_access_key)", n))
            if binary:
                continue
            code = comments.code(line)
            if code is None:
                continue
            line = code
            rules: list[Rule] = []
            if product and lang is not None:
                rules += TRIPWIRES[lang]
                if lang == "python":
                    rules += PYTHON_RUNNER_RULES
            elif runner_lines:
                rules += PYTHON_RUNNER_RULES
            if hooks:
                rules += HOOK_RULES
            for rule in rules:
                if rule.pattern.search(line) and (rule.also is None or rule.also.search(line)):
                    out.append(CheckFailure(rule.code, path, rule.detail_ko, n))
            if product and any(p.search(line) for p in mentions):
                msg = "제품 코드가 수락 테스트 경로나 test id를 언급합니다"
                out.append(CheckFailure("tripwire", path, msg, n))
        # One failure per rule text and file is enough when the line rules saw it too.
        seen = {(f.code, f.detail_ko) for f in out if f.path == path}
        for f in found:
            if (f.code, f.detail_ko) not in seen:
                seen.add((f.code, f.detail_ko))
                out.append(f)
    return out
