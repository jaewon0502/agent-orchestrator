"""Protected repository files (DESIGN §9.3, §7.2 last bullet, §8.1 item 1) and path globs.

Two things live here because intake (orch.cards) and the non-executing check
(orch.checks.nonexec) both need them and neither may import orch.gitops:

1. A small glob dialect for repo-relative POSIX paths, used by ``owns_paths``,
   ``acceptance.paths`` and the protected list:

   - ``**`` as a whole segment matches zero or more segments (``src/**``
     matches ``src``, ``src/a.py`` and ``src/a/b.py``);
   - ``*`` matches any run of characters inside one segment, ``?`` exactly one;
     ``**`` inside a segment (``a**b``) is the same as ``*``;
   - every other character is literal (no ``[...]`` classes, no ``{a,b}``);
   - a trailing ``/`` means ``/**`` (``src/`` is ``src/**``).

   ``glob_match`` is exact for this dialect. ``globs_may_overlap`` is exact too
   (it decides whether some path matches both globs), so it never says "no" when
   two cards could write the same file. ``glob_covers`` is sound but incomplete:
   True means every path of the inner glob matches the outer one; False may be
   a missed case, so callers use it only where False is the stricter answer.

2. The protected list. ``is_protected`` answers with a reason key (see
   ``REASON_KO`` for the text shown to the person). Protection matching is
   case-insensitive: the default macOS file system is, so ``Claude.md`` would
   be read as ``CLAUDE.md``. P1a-DEFAULT: casefold for protection and overlap,
   exact case for ``owns_paths`` membership; both choices are the strict ones.
"""

from __future__ import annotations

import json
import re
import tomllib
from collections.abc import Iterable
from functools import lru_cache
from typing import Any

# ---------------------------------------------------------------------------
# Globs


def _segments(glob: str) -> tuple[str, ...]:
    if glob.endswith("/"):
        glob += "**"
    out: list[str] = []
    for seg in glob.split("/"):
        if seg == "**" and out and out[-1] == "**":
            continue  # a/**/**/b is a/**/b
        out.append(seg)
    return tuple(out)


def _has_wild(seg: str) -> bool:
    return "*" in seg or "?" in seg


@lru_cache(maxsize=8192)
def _seg_regex(seg: str) -> re.Pattern[str]:
    parts = []
    for ch in seg:
        if ch == "*":
            parts.append("[^/]*")
        elif ch == "?":
            parts.append("[^/]")
        else:
            parts.append(re.escape(ch))
    return re.compile("".join(parts), re.DOTALL)


def _seg_match(name: str, seg: str) -> bool:
    if not _has_wild(seg):
        return name == seg
    return _seg_regex(seg).fullmatch(name) is not None


@lru_cache(maxsize=8192)
def _compiled(glob: str) -> tuple[str, ...]:
    return _segments(glob)


def glob_match(path: str, glob: str, *, casefold: bool = False) -> bool:
    """True when the repo-relative POSIX ``path`` matches ``glob`` (dialect above)."""
    if casefold:
        path, glob = path.casefold(), glob.casefold()
    p = path.split("/")
    g = _compiled(glob)
    # Memoized segment walk; "**" either ends or eats one more path segment.
    memo: dict[tuple[int, int], bool] = {}

    def m(i: int, j: int) -> bool:
        key = (i, j)
        if key in memo:
            return memo[key]
        if j == len(g):
            res = i == len(p)
        elif g[j] == "**":
            res = m(i, j + 1) or (i < len(p) and m(i + 1, j))
        else:
            res = i < len(p) and _seg_match(p[i], g[j]) and m(i + 1, j + 1)
        memo[key] = res
        return res

    return m(0, 0)


def matches_any(path: str, globs: Iterable[str], *, casefold: bool = False) -> bool:
    return any(glob_match(path, g, casefold=casefold) for g in globs)


def _seg_overlap(a: str, b: str) -> bool:
    """Exact: is there a non-empty segment name matched by both segment patterns?

    DP over positions; ``*`` may match empty or absorb one item of the other
    side (a literal, ``?`` or the other ``*``). This is the standard
    intersection test for two wildcard patterns over an unbounded alphabet.
    """
    if not _has_wild(a):
        return _seg_match(a, b)
    if not _has_wild(b):
        return _seg_match(b, a)
    memo: dict[tuple[int, int], bool] = {}

    def m(i: int, j: int) -> bool:
        key = (i, j)
        if key in memo:
            return memo[key]
        if i == len(a) and j == len(b):
            res = True
        elif i < len(a) and a[i] == "*":
            res = m(i + 1, j) or (j < len(b) and m(i, j + 1))
        elif j < len(b) and b[j] == "*":
            res = m(i, j + 1) or (i < len(a) and m(i + 1, j))
        elif i < len(a) and j < len(b):
            res = (a[i] == "?" or b[j] == "?" or a[i] == b[j]) and m(i + 1, j + 1)
        else:
            res = False
        memo[key] = res
        return res

    # Both hold a "*", so a common match exists iff the DP finds one; if the only common
    # match were empty, both would be all stars, which also share every non-empty name.
    return m(0, 0)


def globs_may_overlap(a: str, b: str, *, casefold: bool = True) -> bool:
    """True when some path could match both globs (§3.2 item 2).

    Exact for the dialect of this module, so the answer is never a false "no".
    Compared casefolded by default (P1a-DEFAULT, see module docstring): on a
    case-insensitive disk ``src/A.py`` and ``src/a.py`` are one file.
    """
    if casefold:
        a, b = a.casefold(), b.casefold()
    ga, gb = _compiled(a), _compiled(b)
    memo: dict[tuple[int, int], bool] = {}

    def m(i: int, j: int) -> bool:
        key = (i, j)
        if key in memo:
            return memo[key]
        if i == len(ga) and j == len(gb):
            res = True
        elif i < len(ga) and ga[i] == "**":
            res = m(i + 1, j) or (j < len(gb) and m(i, j + 1))
        elif j < len(gb) and gb[j] == "**":
            res = m(i, j + 1) or (i < len(ga) and m(i + 1, j))
        elif i < len(ga) and j < len(gb):
            res = _seg_overlap(ga[i], gb[j]) and m(i + 1, j + 1)
        else:
            res = False
        memo[key] = res
        return res

    return m(0, 0)


def glob_covers(outer: str, inner: str, *, casefold: bool = False) -> bool:
    """True when every path matching ``inner`` also matches ``outer``.

    Sound, not complete: it follows one segment alignment (``**`` in outer
    absorbs any inner segments, ``*`` absorbs one inner segment, a partial
    wildcard covers only literal inner segments it matches). False can mean
    "not proven"; callers treat that as "not covered", the strict side.
    """
    if casefold:
        outer, inner = outer.casefold(), inner.casefold()
    go, gi = _compiled(outer), _compiled(inner)
    memo: dict[tuple[int, int], bool] = {}

    def c(i: int, j: int) -> bool:
        key = (i, j)
        if key in memo:
            return memo[key]
        if j == len(gi):
            res = all(s == "**" for s in go[i:])
        elif i == len(go):
            res = False
        elif go[i] == "**":
            res = c(i + 1, j) or c(i, j + 1)
        elif gi[j] == "**":
            res = False
        else:
            o, n = go[i], gi[j]
            seg_ok = o == n or (o != "" and o.strip("*") == "") or (not _has_wild(n) and _seg_match(n, o))
            res = seg_ok and c(i + 1, j + 1)
        memo[key] = res
        return res

    return c(0, 0)


def literal_prefix(glob: str) -> str:
    """Leading segments of ``glob`` without wildcards, joined (``tests/acc/**`` -> ``tests/acc``)."""
    out = []
    for seg in _compiled(glob):
        if seg == "**" or _has_wild(seg):
            break
        out.append(seg)
    return "/".join(out)


def is_literal(glob: str) -> bool:
    return not any(seg == "**" or _has_wild(seg) for seg in _compiled(glob))


# ---------------------------------------------------------------------------
# Protected list (§9.3)

ACCEPTANCE = "acceptance"
TEST_CONFIG = "test_config"
SNAPSHOT = "snapshot"
CONTRACT = "contract_schema"
DECISIONS = "decision_records"
CI = "ci_config"
GIT_META = "git_meta"
AGENT_CONFIG = "agent_config"
RUNNER = "runner_image"
CONTROL = "orchestrator_control"
PYPROJECT = "pyproject_test_tables"
PACKAGE_JSON = "package_json_test_keys"

#: Text shown to the person for each reason (short, plain Korean).
REASON_KO: dict[str, str] = {
    ACCEPTANCE: "수락 테스트 경로",
    TEST_CONFIG: "테스트 설정 파일",
    SNAPSHOT: "스냅샷·녹화 fixture",
    CONTRACT: "계약 스키마",
    DECISIONS: "결정 기록",
    CI: "CI·훅 설정",
    GIT_META: "git 속성 파일",
    AGENT_CONFIG: "에이전트 설정 파일",
    RUNNER: "실행기 이미지 설정",
    CONTROL: "오케스트레이터 제어 파일",
    PYPROJECT: "pyproject.toml의 테스트 설정",
    PACKAGE_JSON: "package.json의 테스트 설정(jest·babel)",
}

#: Orchestrator control files (§9.3 "따로 취급"): any diff touching them FAILs, plan cards
#: included. P1a-DEFAULT: matched by file name anywhere in the repo, so a product file that
#: happens to be called ``routes.toml`` is also refused; the person changes it by hand.
CONTROL_GLOBS: tuple[str, ...] = (
    "**/policy.toml",
    "**/routes.toml",
    "**/hosts.toml",
    "**/aliases.toml",
    "**/commander.toml",
    "**/commander_prompt.md",
)

#: Test configuration (§9.3). Names match anywhere: pytest and the JS runners pick the
#: nearest config, so a nested one counts as much as the root one.
TEST_CONFIG_GLOBS: tuple[str, ...] = (
    "**/conftest.py",
    "**/sitecustomize.py",
    "**/usercustomize.py",
    "**/*.pth",
    "**/pytest.ini",
    # P1a-DEFAULT: pytest 9 also reads these, ahead of pytest.ini and pyproject.toml.
    "**/pytest.toml",
    "**/.pytest.toml",
    "**/.pytest.ini",
    "**/setup.cfg",
    "**/tox.ini",
    "**/.coveragerc",
    "**/jest.config.*",
    "**/vitest.config.*",
    # P1a-DEFAULT: also vitest workspaces and cargo-nextest config (retries, profiles, JUnit).
    "**/vitest.workspace.*",
    "**/.config/nextest.toml",
    # P1a-DEFAULT: config files the JS runners load as code in the test process: vitest
    # falls back to vite.config.* without a vitest.config.*, and babel-jest loads the
    # babel config (and its plugins) to transform every file under test.
    "**/vite.config.*",
    "**/babel.config.*",
    "**/.babelrc",
    "**/.babelrc.*",
)

#: Snapshots and recorded fixtures (§9.3). P1a-DEFAULT: the exact globs are ours.
SNAPSHOT_GLOBS: tuple[str, ...] = (
    "**/__snapshots__/**",
    "**/*.snap",
    "**/fixtures/recorded/**",
    "**/cassettes/**",
    "**/*.golden",
)

CONTRACT_GLOBS: tuple[str, ...] = ("docs/contracts/**",)

#: Decision records (§10 "결정 기록"): only plan cards write them, and from P2 the manager
#: puts the ones that overlap a card's owns_paths into its worker prompt as constraints.
#: P1a-DEFAULT (DR-13): protected like contracts, so only a plan card changes them.
DECISION_GLOBS: tuple[str, ...] = ("docs/decisions/**",)

#: CI config (§9.3). P1a-DEFAULT: also other CI systems and commit-hook managers, which run
#: code on the person's machine at their next commit.
CI_GLOBS: tuple[str, ...] = (
    ".github/workflows/**",
    ".github/actions/**",
    ".gitlab-ci.yml",
    ".circleci/**",
    "azure-pipelines.yml",
    ".buildkite/**",
    "Jenkinsfile",
    ".travis.yml",
    "bitbucket-pipelines.yml",
    ".pre-commit-config.yaml",
    ".husky/**",
    "lefthook.yml",
    ".githooks/**",
)

#: .gitattributes (§9.3) can switch filters and diff drivers. P1a-DEFAULT: .gitmodules too.
GIT_META_GLOBS: tuple[str, ...] = ("**/.gitattributes", ".gitmodules")

#: Agent config files (§7.2 last bullet): the next worker reads or runs them.
#: P1a-DEFAULT: names match anywhere (Claude Code loads nested CLAUDE.md), ``.agent/**`` is
#: protected whole (rules and workflows), plus CLAUDE.local.md, opencode.jsonc and
#: .devcontainer.json. agy's top-level ``_agents/`` and ``_agent/`` folders too
#: (``adapters.agy.WORKSPACE_RULE_ROOT_NAMES``, same customizations as ``.agents/``).
AGENT_CONFIG_GLOBS: tuple[str, ...] = (
    "**/CLAUDE.md",
    "**/CLAUDE.local.md",
    "**/AGENTS.md",
    "**/GEMINI.md",
    "**/.claude/**",
    "**/.mcp.json",
    "**/.codex/**",
    "**/opencode.json",
    "**/opencode.jsonc",
    "**/.opencode/**",
    "**/.gemini/**",
    "**/.agents/**",
    "**/.agent/**",
    "_agents/**",
    "_agent/**",
    "**/.envrc",
    ".devcontainer/**",
    ".devcontainer.json",
    ".vscode/tasks.json",
)

#: Runner Dockerfile (§7.2). P1a-DEFAULT: the whole ``.orch/`` directory.
RUNNER_GLOBS: tuple[str, ...] = (".orch/**",)

#: (glob, reason) in priority order; the first match is the reason reported.
PROTECTED: tuple[tuple[str, str], ...] = (
    *((g, CONTROL) for g in CONTROL_GLOBS),
    *((g, AGENT_CONFIG) for g in AGENT_CONFIG_GLOBS),
    *((g, TEST_CONFIG) for g in TEST_CONFIG_GLOBS),
    *((g, SNAPSHOT) for g in SNAPSHOT_GLOBS),
    *((g, CONTRACT) for g in CONTRACT_GLOBS),
    *((g, DECISIONS) for g in DECISION_GLOBS),
    *((g, CI) for g in CI_GLOBS),
    *((g, GIT_META) for g in GIT_META_GLOBS),
    *((g, RUNNER) for g in RUNNER_GLOBS),
)

#: Import-hijack files (§8.1 item 1): Python imports or runs them before any test.
#: P1a-DEFAULT: .pyo, .pyd and native modules are added to the §8.1 list. Python imports
#: any ``*.so`` (plain ``.so`` is in EXTENSION_SUFFIXES, ahead of a same-named ``.py``),
#: and Node's require falls back to ``*.node``; the static scan cannot read either.
_HIJACK_NAMES = frozenset({"conftest.py", "sitecustomize.py", "usercustomize.py"})
_HIJACK_SUFFIXES = (".pth", ".pyc", ".pyo", ".pyd", ".so", ".node")
#: P1a-DEFAULT: package metadata anywhere in the tree. pytest imports every ``pytest11``
#: entry point that a ``*.dist-info`` or ``*.egg-info`` on sys.path lists, at startup,
#: the same hijack as conftest.py. (R2 also turns that autoload off, orch.checks.criteria.)
_HIJACK_DIR_SUFFIXES = (".dist-info", ".egg-info")
#: P1a-DEFAULT: top-level modules that would run inside the R2 test process in place of a
#: module the runner imports: pytest and the packages it loads, and the standard library
#: modules the runner imports. They count where a top-level module lives in the usual
#: layouts, the tree root (``python -m pytest``, the R2 image's wrapper, puts the root first
#: on sys.path from the start) and ``src/`` (``pythonpath = src`` puts it there while pytest
#: reads its config, after most imports are done). This rule is the only guard: R2 keeps
#: the root on sys.path for flat repos. A stdlib-named module the runner never imports
#: (``queue.py``, ``secrets.py``, ``src/calendar.py``) that the base already has is an
#: ordinary product module: the tests were written against it. Adding one is refused
#: (``_STDLIB_312``).
#: _RUNNER_MODULES is every non-stdlib package pytest 9.2 imports at startup in orch-r2:p1a
#: (its /opt/pydeps: _pytest, iniconfig, packaging, pluggy, py.py, pygments, pytest).
_RUNNER_MODULES = frozenset({"pytest", "_pytest", "pluggy", "iniconfig", "packaging", "py", "pygments"})
#: Measured, not taken from the manager's Python (review round 3, T1/T15), in orch-r2:p1a
#: (Python 3.12.3, pytest 9.2.0) with the R2 command form (``python3.12 -m pytest
#: --junitxml=... -o junit_family=xunit1 -p no:cacheprovider``, PYTEST_DISABLE_PLUGIN_AUTOLOAD=1)
#: on a flat tree and a ``pythonpath = src`` tree, each run with 39 option sets (default,
#: --doctest-modules/--doctest-glob, -v/-vv/-rA, every --tb style, -x/--maxfail, -s and
#: --capture modes, --import-mode=importlib/append, -k/-m, -W error, log_cli, --pdb, --trace,
#: --setup-show/--setup-plan, --fixtures, --collect-only, collection errors, ...) over tests
#: that pass, fail with long diffs, error, skip, xfail, xpass, warn and use the built-in
#: fixtures and unittest. A meta path finder placed first logged every top-level module that
#: was looked up while the root (or src) was on sys.path, not answered by a builtin or frozen
#: module and not asked for by the tree's own code. A second run put ``<name>.py`` that
#: writes a marker at the root and under src/ for every stdlib name of the image's Python and
#: confirmed the lists (it also caught importlib and warnings, which the logger loads itself).
#: The config file type matters: the runs above used pytest.ini; the marker run repeated with
#: a pyproject.toml (``[tool.pytest.ini_options]``) and a pytest.toml config added tomllib at
#: the root, which pytest imports to read a TOML config, before any test. Not measured:
#: --pastebin (needs the network R2 does not have). A new image (Python or pytest version,
#: plugins) is measured again before it is used: the manager runs ``SHADOW_PROBE_SCRIPT``
#: once per image id and nonexec adds what it found to these lists (DN-32).
_ROOT_STDLIB_SHADOWS = frozenset(
    {
        "__future__", "_bz2", "_compression", "_decimal", "_hashlib", "_json", "_lzma", "_uuid",
        "_weakrefset", "_winapi", "_wmi", "argparse", "ast", "base64", "bdb", "bisect", "bz2",
        "calendar", "cmd", "code", "codeop", "collections", "contextlib", "copy", "copyreg", "csv",
        "dataclasses", "datetime", "decimal", "difflib", "dis", "doctest", "email", "enum",
        "fnmatch", "functools", "getpass", "gettext", "glob", "hashlib", "heapq", "html",
        "importlib", "inspect", "ipaddress", "json", "keyword", "linecache", "locale", "logging",
        "lzma", "msvcrt", "nt", "numbers", "opcode", "operator", "pathlib", "pdb", "platform",
        "pprint", "quopri", "random", "re", "readline", "reprlib", "selectors", "shlex", "shutil",
        "signal", "socket", "string", "struct", "subprocess", "tempfile", "termios", "textwrap",
        "threading", "token", "tokenize", "tomllib", "traceback", "types", "typing", "unittest",
        "urllib", "uuid", "warnings", "weakref", "xml", "zipfile",
        # Python 3.15: traceback imports it at import time, and Python's own list of standard
        # module names leaves it out. Listed ahead of a 3.15 image so a root module of that
        # name cannot stand in for it.
        "_missing_stdlib_info",
    }
)  # fmt: skip
#: Under ``src/`` only the modules the runner first imports after ``pythonpath`` is applied
#: (the doctest and pdb families; the rest are already loaded by then).
_SRC_STDLIB_SHADOWS = frozenset({"cmd", "code", "codeop", "doctest", "getpass", "pdb", "readline", "termios"})
_ROOT_SHADOWS = _RUNNER_MODULES | _ROOT_STDLIB_SHADOWS
_SRC_SHADOWS = _RUNNER_MODULES | _SRC_STDLIB_SHADOWS
#: P1a-DEFAULT (review round 4, U2): every module name of the R2 image's standard library,
#: Python 3.12 (3.12.3 in orch-r2:p1a, plus _wmi from a later 3.12 release), written out so it
#: does not follow the manager's Python. A non-plan card may not ADD a root or ``src/``
#: top-level module with one of these names (``is_stdlib_module``; nonexec checks status A):
#: the root (and ``src/`` under ``pythonpath = src``) comes first on sys.path in the test
#: process, so every later ``import statistics`` there, in a test that uses the standard
#: library as its oracle (``statistics.mean``, ``fractions.Fraction``, ``asyncio.run``) or in
#: a standard module it loads (``unittest.mock`` imports asyncio), would get the build's code.
#: Changing or deleting such a module the base already has stays allowed (T1/T15): the
#: tests were written and pinned against it. A new image Python needs a new list.
_STDLIB_312 = frozenset(
    {
        "__future__", "_abc", "_aix_support", "_ast", "_asyncio", "_bisect", "_blake2", "_bz2",
        "_codecs", "_codecs_cn", "_codecs_hk", "_codecs_iso2022", "_codecs_jp", "_codecs_kr",
        "_codecs_tw", "_collections", "_collections_abc", "_compat_pickle", "_compression",
        "_contextvars", "_crypt", "_csv", "_ctypes", "_curses", "_curses_panel", "_datetime",
        "_dbm", "_decimal", "_elementtree", "_frozen_importlib", "_frozen_importlib_external",
        "_functools", "_gdbm", "_hashlib", "_heapq", "_imp", "_io", "_json", "_locale", "_lsprof",
        "_lzma", "_markupbase", "_md5", "_msi", "_multibytecodec", "_multiprocessing", "_opcode",
        "_operator", "_osx_support", "_overlapped", "_pickle", "_posixshmem", "_posixsubprocess",
        "_py_abc", "_pydatetime", "_pydecimal", "_pyio", "_pylong", "_queue", "_random", "_scproxy",
        "_sha1", "_sha2", "_sha3", "_signal", "_sitebuiltins", "_socket", "_sqlite3", "_sre",
        "_ssl", "_stat", "_statistics", "_string", "_strptime", "_struct", "_symtable", "_thread",
        "_threading_local", "_tkinter", "_tokenize", "_tracemalloc", "_typing", "_uuid",
        "_warnings", "_weakref", "_weakrefset", "_winapi", "_wmi", "_zoneinfo", "abc", "aifc",
        "antigravity", "argparse", "array", "ast", "asyncio", "atexit", "audioop", "base64", "bdb",
        "binascii", "bisect", "builtins", "bz2", "cProfile", "calendar", "cgi", "cgitb", "chunk",
        "cmath", "cmd", "code", "codecs", "codeop", "collections", "colorsys", "compileall",
        "concurrent", "configparser", "contextlib", "contextvars", "copy", "copyreg", "crypt",
        "csv", "ctypes", "curses", "dataclasses", "datetime", "dbm", "decimal", "difflib", "dis",
        "doctest", "email", "encodings", "ensurepip", "enum", "errno", "faulthandler", "fcntl",
        "filecmp", "fileinput", "fnmatch", "fractions", "ftplib", "functools", "gc", "genericpath",
        "getopt", "getpass", "gettext", "glob", "graphlib", "grp", "gzip", "hashlib", "heapq",
        "hmac", "html", "http", "idlelib", "imaplib", "imghdr", "importlib", "inspect", "io",
        "ipaddress", "itertools", "json", "keyword", "lib2to3", "linecache", "locale", "logging",
        "lzma", "mailbox", "mailcap", "marshal", "math", "mimetypes", "mmap", "modulefinder",
        "msilib", "msvcrt", "multiprocessing", "netrc", "nis", "nntplib", "nt", "ntpath",
        "nturl2path", "numbers", "opcode", "operator", "optparse", "os", "ossaudiodev", "pathlib",
        "pdb", "pickle", "pickletools", "pipes", "pkgutil", "platform", "plistlib", "poplib",
        "posix", "posixpath", "pprint", "profile", "pstats", "pty", "pwd", "py_compile", "pyclbr",
        "pydoc", "pydoc_data", "pyexpat", "queue", "quopri", "random", "re", "readline", "reprlib",
        "resource", "rlcompleter", "runpy", "sched", "secrets", "select", "selectors", "shelve",
        "shlex", "shutil", "signal", "site", "smtplib", "sndhdr", "socket", "socketserver", "spwd",
        "sqlite3", "sre_compile", "sre_constants", "sre_parse", "ssl", "stat", "statistics",
        "string", "stringprep", "struct", "subprocess", "sunau", "symtable", "sys", "sysconfig",
        "syslog", "tabnanny", "tarfile", "telnetlib", "tempfile", "termios", "textwrap", "this",
        "threading", "time", "timeit", "tkinter", "token", "tokenize", "tomllib", "trace",
        "traceback", "tracemalloc", "tty", "turtle", "turtledemo", "types", "typing", "unicodedata",
        "unittest", "urllib", "uu", "uuid", "venv", "warnings", "wave", "weakref", "webbrowser",
        "winreg", "winsound", "wsgiref", "xdrlib", "xml", "xmlrpc", "zipapp", "zipfile",
        "zipimport", "zlib", "zoneinfo"
    }
)  # fmt: skip
_STDLIB_312_FOLDED = frozenset(n.casefold() for n in _STDLIB_312)
#: nonexec failure text for an added module with a standard library name (U2).
NEW_STDLIB_MODULE_KO = (
    "저장소 맨 위나 src/ 바로 아래에 표준 라이브러리와 이름이 같은 모듈(statistics.py, asyncio/ 등)을 "
    "새로 만들 수 없습니다. 테스트가 쓰는 표준 라이브러리 모듈을 가립니다. 다른 이름을 쓰세요"
)


def _basename(path: str) -> str:
    return path.rsplit("/", 1)[-1]


def is_control_file(path: str) -> bool:
    return matches_any(path, CONTROL_GLOBS, casefold=True)


def _top_level_module(parts: list[str]) -> tuple[bool, str] | None:
    """(under ``src/``, module) a root or ``src/`` path defines: ``json.py`` and
    ``json/__init__.py`` give json."""
    src = len(parts) > 1 and parts[0] == "src"
    if src:
        parts = parts[1:]
    if len(parts) == 1 and parts[0].endswith(".py"):
        return src, parts[0][: -len(".py")]
    if len(parts) == 2 and parts[1] == "__init__.py":
        return src, parts[0]
    return None


@lru_cache(maxsize=16)
def _shadow_sets(names: frozenset[str]) -> tuple[frozenset[str], frozenset[str]]:
    """(root, src) shadow names: the built-in lists plus measured ``names`` (DN-32)."""
    root = {n.casefold() for n in names if "/" not in n}
    src = {n.casefold()[len(SRC_SHADOW_PREFIX) :] for n in names if n.startswith(SRC_SHADOW_PREFIX)}
    return _ROOT_SHADOWS | root, _SRC_SHADOWS | src


def is_shadow_module(
    path: str, *, plugin_modules: Iterable[str] = (), shadow_names: Iterable[str] | None = None
) -> bool:
    """A root or ``src/`` module the R2 runner would import in place of its own (see
    ``_ROOT_STDLIB_SHADOWS``), or a file on the import path of a plugin the base test
    config names with ``-p`` (``plugin_modules``, dotted): pytest imports those at startup.
    ``shadow_names``: names measured on the R2 image in use (``parse_shadow_probe``); they
    only add to the built-in lists."""
    parts = path.casefold().split("/")
    top = _top_level_module(parts)
    root, src = (
        (_ROOT_SHADOWS, _SRC_SHADOWS) if shadow_names is None else _shadow_sets(frozenset(shadow_names))
    )
    if top is not None and top[1] in (src if top[0] else root):
        return True
    rel = parts[1:] if len(parts) > 1 and parts[0] == "src" else parts
    for dotted in plugin_modules:
        segs = [s for s in dotted.casefold().split(".") if s]
        for i in range(1, len(segs) + 1):
            if rel in (segs[:i] + ["__init__.py"], segs[: i - 1] + [segs[i - 1] + ".py"]):
                return True
    return False


def is_stdlib_module(path: str) -> bool:
    """A root or ``src/`` top-level module named like a module of the R2 image's standard
    library (``_STDLIB_312``): a non-plan card may change or delete one, not add one (U2)."""
    top = _top_level_module(path.casefold().split("/"))
    return top is not None and top[1] in _STDLIB_312_FOLDED


def is_import_hijack(
    path: str,
    *,
    shadow: bool = True,
    plugin_modules: Iterable[str] = (),
    shadow_names: Iterable[str] | None = None,
) -> bool:
    """§8.1 item 1: conftest, sitecustomize, usercustomize, ``*.pth``, bytecode and native
    modules, package metadata (``*.dist-info``, ``*.egg-info``), and (``shadow``) top-level
    modules that would replace one the runner imports (``is_shadow_module``)."""
    parts = path.casefold().split("/")
    name = parts[-1]
    if name in _HIJACK_NAMES or name.endswith(_HIJACK_SUFFIXES):
        return True
    if any(p.endswith(_HIJACK_DIR_SUFFIXES) for p in parts):
        return True
    return shadow and is_shadow_module(path, plugin_modules=plugin_modules, shadow_names=shadow_names)


# ---------------------------------------------------------------------------
# Measuring the shadow names on an R2 image (DN-32, code enforcement 2026-12-06)

#: Measured names are stored as ``name`` (a module at the tree root) or ``src/name``
#: (directly under ``src/``) in one list per image id (``store.merge_image_shadow_names``).
SRC_SHADOW_PREFIX = "src/"
#: The built-in lists in that form; the manager stores them with every measurement, so a
#: stored list is never smaller than the built-in one.
BUILTIN_SHADOW_NAMES: tuple[str, ...] = tuple(
    sorted(_ROOT_SHADOWS | {SRC_SHADOW_PREFIX + n for n in _SRC_SHADOWS})
)
#: Last line the probe writes when it ran to the end.
SHADOW_PROBE_DONE = "DONE"
#: The measurement the review round 3 lists came from (T1/T15), run by the manager as one
#: free R2 job (``--network=none``, no tree) the first time an image id is used: for every
#: standard library name of the image's Python, a ``<name>.py`` that writes a marker sits at
#: the tree root, then under ``src/``, with a pytest.ini, a pyproject.toml and a pytest.toml
#: config (a TOML config makes pytest import tomllib), and the R2 pytest form runs once.
#: P1a-DEFAULT: ``python3 -m pytest`` (the root is on sys.path from the start, so it finds
#: at least what the ``pytest`` script finds). ``sh -c <script> sh <out file>``: the result
#: lines go to the out file (the R2 job reads it back like a JUnit file), never to stdout.
SHADOW_PROBE_SCRIPT = r"""set -u
out=$1
: > "$out" || exit 3
export PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 PYTHONDONTWRITEBYTECODE=1
names=$(python3 -c 'import sys; b = set(sys.builtin_module_names)
print(" ".join(sorted(n for n in sys.stdlib_module_names if n.isidentifier() and n not in b)))') || exit 3
w=$(mktemp -d /tmp/orch-shadow.XXXXXX) || exit 3
for cfg in ini pyproject pytesttoml; do
for layout in root src; do
  for n in $names; do
    r=$w/$cfg-$layout-$n
    mkdir -p "$r/tests"
    if [ $layout = root ]; then mod=$r/$n.py; pp=.; else mkdir -p "$r/src"; mod=$r/src/$n.py; pp=src; fi
    case $cfg in
      ini) printf '[pytest]\npythonpath = %s\n' $pp > "$r/pytest.ini" ;;
      pyproject) printf '[project]\nname = "x"\n\n[tool.pytest.ini_options]\npythonpath = ["%s"]\n' $pp \
        > "$r/pyproject.toml" ;;
      pytesttoml) printf '[pytest]\npythonpath = ["%s"]\n' $pp > "$r/pytest.toml" ;;
    esac
    printf 'import os\nopen(os.environ["MARK"], "a").write("x")\n' > "$mod"
    printf 'def test_ok():\n    assert 1\n\n\ndef test_fail():\n    assert {"a": 1} == {"a": 2}\n' \
      > "$r/tests/test_x.py"
    (cd "$r" && MARK="$r.mark" timeout 60 python3 -m pytest -q -o junit_family=xunit1 -p no:cacheprovider \
      --junitxml="$r.xml" >/dev/null 2>&1 </dev/null)
    [ -f "$r.mark" ] && echo "IMPORTED $cfg $layout $n" >> "$out"
    rm -rf "$r" "$r.mark" "$r.xml"
  done
done
done
echo DONE >> "$out"
"""
_PROBE_CONFIGS = ("ini", "pyproject", "pytesttoml")
_PROBE_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,99}")


def parse_shadow_probe(text: str) -> tuple[str, ...]:
    """The names ``SHADOW_PROBE_SCRIPT`` measured (``name`` / ``src/name``, sorted).

    Raises ValueError when the probe did not run to the end or saw no import at all for a
    config (a broken image or runner): such a run proves nothing and is not stored."""
    lines = text.splitlines()
    if SHADOW_PROBE_DONE not in (line.strip() for line in lines):
        raise ValueError("the probe did not finish")
    names: set[str] = set()
    seen_root: set[str] = set()
    for line in lines:
        parts = line.split()
        if len(parts) != 4 or parts[0] != "IMPORTED":
            continue
        _, cfg, layout, name = parts
        if cfg not in _PROBE_CONFIGS or layout not in ("root", "src") or not _PROBE_NAME.fullmatch(name):
            continue
        if layout == "root":
            seen_root.add(cfg)
            names.add(name)
        else:
            names.add(SRC_SHADOW_PREFIX + name)
    missing = [cfg for cfg in _PROBE_CONFIGS if cfg not in seen_root]
    if missing:
        raise ValueError(f"the probe saw no import at all ({', '.join(missing)})")
    return tuple(sorted(names))


def is_pyproject(path: str) -> bool:
    """pyproject.toml is protected only in part: see ``pyproject_protected_change``."""
    return _basename(path).casefold() == "pyproject.toml"


def is_protected(path: str, *, acceptance_paths: Iterable[str] = ()) -> str | None:
    """Reason key when ``path`` is a protected repo file (§9.3), else None.

    ``acceptance_paths`` are the goal's (or repo's) acceptance globs; they are
    passed in, never hardcoded. Control files win over every other reason
    because no card kind may change them. pyproject.toml is not reported here.
    """
    for glob, reason in PROTECTED:
        if reason == CONTROL and glob_match(path, glob, casefold=True):
            return CONTROL
    if matches_any(path, acceptance_paths, casefold=True):
        return ACCEPTANCE
    for glob, reason in PROTECTED:
        if glob_match(path, glob, casefold=True):
            return reason
    return None


def protected_globs(*, acceptance_paths: Iterable[str] = ()) -> tuple[tuple[str, str], ...]:
    """The protected list as (glob, reason), acceptance globs included (for intake)."""
    acc = tuple((g, ACCEPTANCE) for g in acceptance_paths)
    return PROTECTED[: len(CONTROL_GLOBS)] + acc + PROTECTED[len(CONTROL_GLOBS) :]


# ---------------------------------------------------------------------------
# pyproject.toml: only the test tables are protected (§9.3)


def _test_tables(text: str | bytes | None) -> dict[str, Any] | None:
    """The protected parts of a pyproject.toml, or None when it does not parse.

    ``[tool.pytest*]`` and ``[tool.coverage*]`` per §9.3. P1a-DEFAULT: also the
    ``pytest11`` entry points (``[project.entry-points.pytest11]`` and poetry's
    plugins table), which make pytest import a plugin module, the same hijack as
    conftest.py once the package is installed in the R2 copy.
    """
    if text is None:
        return {}
    if isinstance(text, bytes):
        try:
            text = text.decode("utf-8")
        except UnicodeDecodeError:
            return None
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError:
        return None
    out: dict[str, Any] = {}
    tool = data.get("tool")
    if isinstance(tool, dict):
        for key, value in tool.items():
            if key.startswith(("pytest", "coverage")):
                out[f"tool.{key}"] = value
        poetry = tool.get("poetry")
        if isinstance(poetry, dict) and isinstance(poetry.get("plugins"), dict):
            if "pytest11" in poetry["plugins"]:
                out["tool.poetry.plugins.pytest11"] = poetry["plugins"]["pytest11"]
    project = data.get("project")
    if isinstance(project, dict) and isinstance(project.get("entry-points"), dict):
        if "pytest11" in project["entry-points"]:
            out["project.entry-points.pytest11"] = project["entry-points"]["pytest11"]
    return out


def pyproject_protected_change(old_text: str | bytes | None, new_text: str | bytes | None) -> bool:
    """True when the protected pyproject.toml tables differ between two versions.

    ``None`` stands for "file absent" (added or deleted). A version that does
    not parse counts as a change unless both texts are identical: the check
    cannot prove the test tables are untouched, so it takes the strict side.
    """
    if old_text == new_text:
        return False
    old, new = _test_tables(old_text), _test_tables(new_text)
    if old is None or new is None:
        return True
    return old != new


# ---------------------------------------------------------------------------
# package.json: only the keys the JS runners read as test config (§9.3)

#: P1a-DEFAULT: Jest takes its whole config (setupFiles, transform, ...) from the ``jest``
#: key when there is no jest.config.*, and babel-jest the babel config from ``babel``.
#: Both run as code in the test process, like the files in TEST_CONFIG_GLOBS.
PACKAGE_JSON_TEST_KEYS: tuple[str, ...] = ("jest", "babel")


def is_package_json(path: str) -> bool:
    """package.json is protected only in part: see ``package_json_protected_change``."""
    return _basename(path).casefold() == "package.json"


def _package_json_keys(text: str | bytes | None) -> dict[str, Any] | None:
    """The protected keys of a package.json, or None when it is not a JSON object."""
    if text is None:
        return {}
    if isinstance(text, bytes):
        try:
            text = text.decode("utf-8-sig")
        except UnicodeDecodeError:
            return None
    try:
        data = json.loads(text.removeprefix("﻿"))
    except ValueError:
        return None
    if not isinstance(data, dict):
        return None
    return {k: data[k] for k in PACKAGE_JSON_TEST_KEYS if k in data}


def package_json_protected_change(old_text: str | bytes | None, new_text: str | bytes | None) -> bool:
    """True when the ``jest`` or ``babel`` key differs between two package.json versions.

    Same contract as ``pyproject_protected_change``: None is an absent file, and a
    version that does not parse counts as a change unless both texts are identical.
    """
    if old_text == new_text:
        return False
    old, new = _package_json_keys(old_text), _package_json_keys(new_text)
    if old is None or new is None:
        return True
    return old != new
