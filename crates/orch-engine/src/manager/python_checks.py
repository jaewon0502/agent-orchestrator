"""Whole-module Python checks of the engine's non-executing stage (PORTING.md §6.1, second option).

A copy of the ast part of the frozen reference (src/orch/checks/static.py, scan, and
pipeline.repo_module_names), run once per check with the operator's interpreter under
``-I -S``. Each finding is a stable key in place of the reference's message; the engine
maps the keys that equal a line rule's message for its own de-duplication.

Input, in the working directory: ``manifest.json``; ``paths``, the target tree's paths
as raw bytes each ended by NUL; ``files/<n>``, the raw bytes of the n-th changed file;
``repo/<i>``, the raw bytes of the i-th tree path when the manifest asks for the index
(only regular ``.py`` blobs are written; a missing one reads as None, as in
``pipeline._repo_source``). Output on stdout: one JSON list with an object per file.

Keep this file in step with the reference; tests/check_parity.rs compares the two.
"""

from __future__ import annotations

import ast
import codecs
import io
import json
import os
import re
import sys
import tokenize
from dataclasses import dataclass

_HOOK_KO = "hook"
_PATCH_KO = "patch"
_PLUGINS_KO = "plugins"
#: pipeline.MAX_SCAN_CHARS, and the binary sniff of Canonical.blob_text.
_MAX_SCAN_CHARS = 4 * 1024 * 1024
_BINARY_SNIFF = 8000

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
    "pytest": "import_pytest",
    "_pytest": "internal_module",
    "pluggy": "import_pluggy",
}
_TEST_IMPORT_KO = "test_import"
_STRING_KO = "runs_under"
#: Test files: runner internals named as strings (``sys.modules["_pytest.python"]``,
#: ``MonkeyPatch().setattr("_pytest...")``). ``PYTEST_*`` names are not flagged there.
_RUNNER_INTERNAL = re.compile(r"(?:_pytest|pluggy)(?:\..+)?")
_INTERNAL_NAME_KO = "internal_name"
#: Calls that hand back a module object by name.
_IMPORT_CALLS = frozenset({"import_module", "__import__"})
_THROUGH_KO = "through"
_LOCAL_PATCH_KO = "local_patch"
#: P1a-DEFAULT (§3.1 v4): the injected JUnit path is on the runner's command line under
#: this directory; product code has no reason to name either.
_JUNIT_DIR = "/out"
_JUNIT_KO = "junit"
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


def _repo_read(index: dict[str, int]):
    def read(path: str) -> bytes | None:
        i = index.get(path)
        if i is None:
            return None
        try:
            with open(os.path.join("repo", str(i)), "rb") as f:
                data = f.read(_MAX_SCAN_CHARS + 1)
        except FileNotFoundError:
            return None
        if len(data) > _MAX_SCAN_CHARS or b"\0" in data[:_BINARY_SNIFF]:
            return None
        return data

    return read


def _file(entry: dict, local_modules, index) -> dict:
    """The ast part of ``static.scan`` for one changed Python file."""
    with open(os.path.join("files", str(entry["file"])), "rb") as f:
        raw = f.read()
    out: dict = {"parsed": None, "keys": []}
    data = raw
    diff = entry["diff"]
    enc = _python_encoding(raw)
    out["encoding"] = enc
    if enc is not None and enc not in ("utf-8", "utf-8-sig"):
        data = raw.decode(enc, errors="replace").encode("utf-8")
        out["decoded"] = data.decode("utf-8")
        diff = None
    if entry["hijack"]:
        return out
    tree, _ = _parse_python(raw)
    out["parsed"] = tree is not None
    if tree is None:
        return out
    product = entry["product"]
    hits = _python_hits(
        tree,
        product=product,
        local_modules=local_modules,
        runner_imports_product=entry["imports_product"],
        index=index,
        path=entry["path"],
    )
    text = data.decode("utf-8", errors="replace")
    lines: set[int] | None = None
    if diff is not None:
        nums = diff["numbers"]
        if nums is not None and "\r" not in text.replace("\r\n", ""):
            lines = set(nums)
        else:
            lines = _added_line_numbers(text, diff["lines"])
    keys: list[str] = []
    for h in hits:
        if lines is None or any(n in lines for n in range(h.line, h.end_line + 1)):
            if h.detail_ko not in keys:
                keys.append(h.detail_ko)
    out["keys"] = keys
    return out


def main() -> None:
    with open("manifest.json", encoding="utf-8") as f:
        manifest = json.load(f)
    with open("paths", "rb") as f:
        records = f.read().split(b"\0")[:-1]
    paths = [os.fsdecode(p) for p in records]
    local_modules = repo_module_names(paths)
    index = None
    if manifest["index"]:
        positions = {p: i for i, p in enumerate(paths)}
        index = _ModuleIndex(RepoSource(paths=tuple(paths), read=_repo_read(positions)), local_modules)
    results = [_file(e, local_modules, index) for e in manifest["files"]]
    sys.stdout.write(json.dumps(results, ensure_ascii=True))


main()
