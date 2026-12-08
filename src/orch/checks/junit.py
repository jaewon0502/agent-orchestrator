"""JUnit XML reader for R2 results (DESIGN §3.1 second bullet, §8.1 items 3-4).

The file is untrusted: it is written next to worker code inside the R2
container, and code running in the test process can rewrite it (§3.1 v4).
So the reader refuses DTDs and entity declarations, any encoding other than
UTF-8, and anything above a size cap, and it never follows external
references. What it returns is a normalized view that does not depend on the
runner: one entry per test id with status passed, failed, error or skipped.

Formats: pytest (``--junitxml``; the manager injects ``junit_family=xunit1``
so each testcase carries ``file``), jest (jest-junit, with the templates
``orch.checks.criteria`` injects), vitest (``--reporter=junit``), gotestsum
(``--junitfile``) and cargo nextest (junit profile).

Test ids:
- pytest: the node id ``path::Class::name[params]``, rebuilt from
  ``file``/``classname``/``name`` (``mangle_test_address`` in pytest's
  junitxml is the inverse).
- everything else: ``classname::name`` (vitest and our jest templates put
  the file path in ``classname``; gotestsum the package; nextest the binary).
"""

from __future__ import annotations

import re
import unicodedata
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from enum import StrEnum
from functools import cached_property

#: Largest JUnit file accepted. The R2 ``/out`` tmpfs is larger, so the cap
#: here is what decides (orch.runners.docker reads at most this + 1 bytes).
MAX_JUNIT_BYTES = 16 * 1024 * 1024
#: Longest test id kept; longer ids are cut (they still compare equal run to run).
MAX_ID_CHARS = 2000
_MESSAGE_CHARS = 500

#: Format names. ``parse_junit(runner=...)`` also accepts DoneCriterion.runner values.
PYTEST = "pytest"
JEST = "jest"
VITEST = "vitest"
GOTESTSUM = "gotestsum"
NEXTEST = "nextest"
GENERIC = "generic"

_RUNNER_FORMAT = {
    "pytest": PYTEST,
    "jest": JEST,
    "vitest": VITEST,
    "go": GOTESTSUM,
    "gotestsum": GOTESTSUM,
    "cargo": NEXTEST,
    "nextest": NEXTEST,
    "cargo-nextest": NEXTEST,
}

_ENCODING_DECL = re.compile(rb"""^<\?xml[^>]*?\bencoding\s*=\s*["']([A-Za-z0-9._-]+)["']""")
_UTF8_NAMES = {"utf-8", "utf8", "us-ascii", "ascii"}


class JUnitError(ValueError):
    """The file was refused or could not be read. ``str(e)`` is Korean, for the person."""


class CaseStatus(StrEnum):
    PASSED = "passed"
    FAILED = "failed"
    ERROR = "error"
    SKIPPED = "skipped"


#: Worst status wins when one id appears more than once.
_RANK = {CaseStatus.PASSED: 0, CaseStatus.SKIPPED: 1, CaseStatus.ERROR: 2, CaseStatus.FAILED: 3}


@dataclass(frozen=True, kw_only=True)
class CaseResult:
    id: str
    status: CaseStatus
    #: pytest xfail: the test failed as expected and is reported as skipped (§3.1 counts it).
    xfail: bool = False
    #: pytest strict xfail that passed: reported as a failure, but the test body did
    #: not fail. A red check must not accept it (§3.2 item 6).
    xpass_strict: bool = False
    #: The runner itself retried the test (nextest flakyFailure/rerunFailure). Counted
    #: as failed: the manager does its own reruns (§5 flaky tests).
    retried: bool = False
    message: str = ""


@dataclass(frozen=True, kw_only=True)
class JUnitReport:
    format: str
    cases: tuple[CaseResult, ...]  # unique ids, sorted
    #: Files or packages that failed to load, so their tests were never collected.
    collection_errors: tuple[str, ...] = ()
    #: Not in JUnit at all; the caller fills it from runner output (``pytest_deselected``).
    deselected: int = 0
    #: DN-18: (collection error id, module, name) of the Python import error each names
    #: (``import_error``), sorted. Worker-writable text: a hint for the build preview only.
    collection_missing: tuple[tuple[str, str, str], ...] = ()

    @cached_property
    def by_id(self) -> dict[str, CaseResult]:
        return {c.id: c for c in self.cases}

    def _count(self, status: CaseStatus) -> int:
        return sum(1 for c in self.cases if c.status is status)

    @property
    def collected(self) -> int:
        """Tests the runner reported (any status). Collection errors are not tests."""
        return len(self.cases)

    @property
    def passed(self) -> int:
        return self._count(CaseStatus.PASSED)

    @property
    def failed(self) -> int:
        return self._count(CaseStatus.FAILED)

    @property
    def errors(self) -> int:
        return self._count(CaseStatus.ERROR)

    @property
    def skipped(self) -> int:
        """Skipped tests, xfail included."""
        return self._count(CaseStatus.SKIPPED)

    @property
    def xfail(self) -> int:
        return sum(1 for c in self.cases if c.xfail)

    @property
    def skipped_total(self) -> int:
        """skip + xfail + deselect, the number §3.1 ``expect.skipped`` bounds."""
        return self.skipped + self.deselected

    def counts(self) -> dict[str, int]:
        return {
            "collected": self.collected,
            "passed": self.passed,
            "failed": self.failed,
            "errors": self.errors,
            "skipped": self.skipped,
            "xfail": self.xfail,
            "deselected": self.deselected,
            "collection_errors": len(self.collection_errors),
        }


def format_for_runner(runner: str | None) -> str | None:
    """Map a DoneCriterion.runner value to a JUnit format name (None: unknown)."""
    if runner is None:
        return None
    return _RUNNER_FORMAT.get(runner.strip().lower())


# ---------------------------------------------------------------------------
# Safe loading


def _check_bytes(data: bytes, max_bytes: int) -> bytes:
    if not isinstance(data, bytes | bytearray):
        raise JUnitError("JUnit 내용이 바이트가 아님")
    if len(data) > max_bytes:
        raise JUnitError(f"JUnit 파일이 너무 큼 ({len(data)}바이트, 상한 {max_bytes})")
    data = bytes(data)
    if data.startswith(b"\xef\xbb\xbf"):
        data = data[3:]
    if data[:2] in (b"\xff\xfe", b"\xfe\xff") or data[:4] in (b"\x00\x00\xfe\xff", b"\xff\xfe\x00\x00"):
        raise JUnitError("JUnit 파일이 UTF-8이 아님")
    try:
        data.decode("utf-8")
    except UnicodeDecodeError as e:
        raise JUnitError("JUnit 파일이 UTF-8이 아님") from e
    m = _ENCODING_DECL.match(data.lstrip())
    if m and m.group(1).decode("ascii").lower() not in _UTF8_NAMES:
        raise JUnitError("JUnit 파일이 UTF-8이 아님")
    upper = data.upper()
    if b"<!DOCTYPE" in upper or b"<!ENTITY" in upper:
        raise JUnitError("JUnit 파일에 DTD나 엔티티 선언이 있어 거부함")
    return data


def _load(data: bytes) -> ET.Element:
    parser = ET.XMLParser()
    try:
        parser.feed(data)
        return parser.close()
    except ET.ParseError as e:
        raise JUnitError(f"JUnit XML을 읽지 못함 ({e})") from e


# ---------------------------------------------------------------------------
# Normalization


#: Control, format (bidi, zero width), surrogate and line/paragraph separator characters.
_DROP_CATEGORIES = frozenset({"Cc", "Cf", "Cs", "Zl", "Zp"})


def _clean(text: str | None, limit: int = MAX_ID_CHARS, *, flatten: bool = False) -> str:
    """Drop invisible and control characters, cut to ``limit``. ``flatten`` turns
    tabs and newlines into spaces first (messages), ids just lose them."""
    if not text:
        return ""
    if flatten:
        text = " ".join(text.split())
    return "".join(ch for ch in text if unicodedata.category(ch) not in _DROP_CATEGORIES)[:limit]


def _detect(root: ET.Element) -> str:
    names = {root.get("name", "")}
    suites = [root] if root.tag == "testsuite" else list(root.iter("testsuite"))
    names.update(s.get("name", "") for s in suites)
    if "pytest tests" in names or "pytest" in names:
        return PYTEST
    if "jest tests" in names:
        return JEST
    if "vitest tests" in names:
        return VITEST
    if "nextest-run" in names:
        return NEXTEST
    for prop in root.iter("property"):
        if prop.get("name") == "go.version":
            return GOTESTSUM
    for sk in root.iter("skipped"):
        if (sk.get("type") or "").startswith("pytest."):
            return PYTEST
    return GENERIC


def _dotted_to_path(dotted: str) -> str:
    return dotted.replace(".", "/") + ".py"


def _pytest_id(classname: str, name: str, file: str | None) -> str:
    """Rebuild the pytest node id (inverse of pytest's ``mangle_test_address``)."""
    if not classname:
        # Module-level entry: collection error or a module skipped at collection.
        return file or _dotted_to_path(name)
    if file:
        # pytest drops only a ".py" suffix from the dotted path; a file another collector
        # reads (a doctest ``test*.txt``, a custom python_files name kept by a plugin) keeps
        # its suffix: classname "tests.helpers.testx.txt" for "tests/helpers/testx.txt"
        # (review round 4, U1: such cases must map to their file to be placed).
        module = (file[:-3] if file.endswith(".py") else file).replace("/", ".")
        if classname == module:
            return f"{file}::{name}"
        if classname.startswith(module + "."):
            return "::".join([file, *classname[len(module) + 1 :].split("."), name])
    # No usable ``file`` (xunit2, or a test inherited from another module): trailing
    # components that start with an upper-case letter are classes (pytest's
    # default ``python_classes = Test*``), the rest is the module path.
    # P1a-DEFAULT: a guess; the manager always injects junit_family=xunit1.
    parts = classname.split(".")
    i = len(parts)
    while i > 1 and parts[i - 1][:1].isupper():
        i -= 1
    return "::".join([_dotted_to_path(".".join(parts[:i])), *parts[i:], name])


def _message(el: ET.Element | None) -> str:
    if el is None:
        return ""
    return _clean(el.get("message") or el.text or "", _MESSAGE_CHARS, flatten=True)


def _case(fmt: str, tc: ET.Element) -> tuple[CaseResult, bool]:
    """Return the normalized case and whether it is a collection (load) error."""
    classname = _clean(tc.get("classname"))
    name = _clean(tc.get("name"))
    if fmt == PYTEST:
        tid = _pytest_id(classname, name, _clean(tc.get("file")) or None)
    else:
        tid = f"{classname}::{name}" if classname else name
    tid = tid[:MAX_ID_CHARS]

    failure = tc.find("failure")
    error = tc.find("error")
    skipped = tc.find("skipped")
    retried = any(
        tc.find(tag) is not None for tag in ("flakyFailure", "flakyError", "rerunFailure", "rerunError")
    )
    xfail = xpass_strict = False
    collection = False
    if failure is not None:
        status, msg = CaseStatus.FAILED, _message(failure)
        xpass_strict = fmt == PYTEST and msg.startswith("[XPASS(strict)]")
        # vitest reports a test file that failed to load as a testcase named after the file.
        collection = fmt == VITEST and classname != "" and classname == name
        # gotestsum reports a package that failed before its tests ran (build error,
        # TestMain exit) as a synthetic TestMain failure.
        collection = collection or (fmt == GOTESTSUM and name == "TestMain")
    elif error is not None:
        status, msg = CaseStatus.ERROR, _message(error)
        # pytest: append_collect_error writes message "collection failure".
        # jest-junit (reportTestSuiteErrors) writes <error> only for a suite that failed to run.
        collection = (fmt == PYTEST and msg == "collection failure") or fmt == JEST
    elif retried:
        status, msg = CaseStatus.FAILED, "runner retried this test"
    elif skipped is not None:
        status, msg = CaseStatus.SKIPPED, _message(skipped)
        xfail = fmt == PYTEST and skipped.get("type") == "pytest.xfail"
    else:
        status, msg = CaseStatus.PASSED, ""
    case = CaseResult(
        id=tid, status=status, xfail=xfail, xpass_strict=xpass_strict, retried=retried, message=msg
    )
    return case, collection


def parse_junit(data: bytes, *, runner: str | None = None, max_bytes: int = MAX_JUNIT_BYTES) -> JUnitReport:
    """Parse one JUnit file. ``runner`` (a DoneCriterion.runner value) picks the
    format; without it the format is detected from suite names.

    Raises ``JUnitError`` for refused or unreadable input.
    """
    root = _load(_check_bytes(data, max_bytes))
    if root.tag not in ("testsuites", "testsuite"):
        raise JUnitError(f"JUnit 최상위 요소가 아님 ({_clean(root.tag, 50)})")
    fmt = format_for_runner(runner) or _detect(root)
    if fmt == PYTEST:
        _check_pytest_totals(root)

    merged: dict[str, CaseResult] = {}
    collection_errors: list[str] = []
    missing: dict[str, tuple[str, str]] = {}
    for tc in root.iter("testcase"):
        case, collection = _case(fmt, tc)
        if collection:
            collection_errors.append(case.id)
            found = _collection_import_error(tc)
            if found is not None:
                missing.setdefault(case.id, found)
            continue
        prev = merged.get(case.id)
        if prev is None or _RANK[case.status] > _RANK[prev.status]:
            merged[case.id] = case
    return JUnitReport(
        format=fmt,
        cases=tuple(merged[k] for k in sorted(merged)),
        collection_errors=tuple(sorted(set(collection_errors))),
        collection_missing=tuple(sorted((k, *v) for k, v in missing.items())),
    )


#: DN-18: a Python import error as pytest writes it in a failure, a setup error, an
#: ``importorskip`` skip or a collection error ("No module named 'x'", "cannot import
#: name 'n' from 'x'").
_IMPORT_ERROR = re.compile(
    r"No module named '([A-Za-z_][A-Za-z0-9_.]{0,200})'"
    r"|cannot import name '([^'\n]{1,200})' from '([A-Za-z_][A-Za-z0-9_.]{0,200})'"
)


def import_error(text: str | None) -> tuple[str, str] | None:
    """(module, name) of the last Python import error in ``text``, else None (DN-18). The
    name is "" for "No module named 'module'", the missing name for "cannot import name
    'name' from 'module'". The last one: a collection error's traceback quotes source
    lines before the error line."""
    found = _IMPORT_ERROR.findall(text or "")
    if not found:
        return None
    missing, name, source = found[-1]
    module = (missing or source).rstrip(".")
    return (module, name if not missing else "") if module else None


def _collection_import_error(tc: ET.Element) -> tuple[str, str] | None:
    el = tc.find("error")
    if el is None:
        el = tc.find("failure")
    if el is None:
        return None
    return import_error(f"{el.get('message') or ''}\n{el.text or ''}")


#: (testsuite attribute, element) pairs pytest's junitxml counts one for one: every
#: ``<failure>``, ``<error>`` and ``<skipped>`` it writes adds one to the suite's total.
_PYTEST_TOTALS = (("failures", "failure"), ("errors", "error"), ("skipped", "skipped"))


def _check_pytest_totals(root: ET.Element) -> None:
    """pytest writes the suite totals with the elements; a file whose totals and elements
    disagree was edited after pytest wrote it (§3.1 v4: code in the test process can).

    P1a-DEFAULT: pytest format only (nextest counts retries in ``failures``); a total
    that is absent or not a number is not compared; nested suites are skipped.
    """
    suites = [root] if root.tag == "testsuite" else list(root.iter("testsuite"))
    for suite in suites:
        if any(s is not suite for s in suite.iter("testsuite")):
            continue
        for attr, tag in _PYTEST_TOTALS:
            raw = (suite.get(attr) or "").strip()
            if not raw.isdigit():
                continue
            found = sum(1 for _ in suite.iter(tag))
            if int(raw) != found:
                raise JUnitError(
                    f"JUnit 파일의 합계와 테스트 결과가 맞지 않음 ({attr}={int(raw)}, <{tag}> {found}개)"
                )


_DESELECTED = re.compile(r"\b(\d+) deselected\b")
_ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
#: The header of pytest's short test summary ("=== short test summary info ===").
_SHORT_SUMMARY = re.compile(r"=+ short test summary info =+")
#: A line of that block: an outcome word in capitals, then the node id.
_SHORT_LINE = re.compile(r"([A-Z][A-Z_]*(?:\[[^\]]*\])?(?: \([^)]*\))?) (.+)")
_BAD = frozenset({CaseStatus.FAILED, CaseStatus.ERROR})


def pytest_output_problem(report: JUnitReport, output: str) -> str | None:
    """Korean reason when pytest's short test summary names a test as FAILED or ERROR that
    the JUnit file shows as passed or skipped.

    P1a-DEFAULT (§3.1 v4): pytest prints its short test summary after the JUnit file is
    written, so code that rewrites the file at exit (an ``atexit`` hook, then
    ``os._exit(0)``) still leaves the real outcome on stdout. Only lines of a block
    under the "short test summary info" header count, and only ids that are tests
    of the JUnit file: an inner run's output that a meta-test prints (pytester, a
    subprocess) names its own tests. Not seen: a block pushed out of the output
    tail, a criterion that hides the block (``-rN``), node ids printed relative to
    another directory than the JUnit names, and code in the test process that
    rewrites the file while pytest writes it and ends the process before the
    summary (review round 4, U3). Requiring pytest's final stats line would not
    close that: the same code can print one, and ``-qq`` honestly prints none. That
    in-process residual is left to the tripwires and the judge until a result
    channel outside the test process (§3.1, §8.1 item 3: next step).
    """
    ok_ids = {c.id for c in report.cases if c.status not in _BAD}
    if not ok_ids:
        return None
    in_block = False
    for line in _ANSI.sub("", output or "").splitlines():
        if _SHORT_SUMMARY.fullmatch(line.strip()):
            in_block = True
            continue
        m = _SHORT_LINE.fullmatch(line.rstrip()) if in_block else None
        if m is None:
            in_block = False
            continue
        if m.group(1) not in ("FAILED", "ERROR"):
            continue
        rest = m.group(2)
        # "<id> - <message>"; an id may hold " - " itself (a parameter), so try each cut.
        cuts = [rest] + [rest[:i] for i in range(len(rest)) if rest.startswith(" - ", i)]
        hit = next((c for c in cuts if c in ok_ids), None)
        if hit is not None:
            shown = _clean(hit, 200)
            return f"pytest 출력에서 {m.group(1)}인 테스트가 JUnit 파일에서는 통과나 건너뜀입니다: {shown}"
    return None


def pytest_deselected(output: str) -> int:
    """Deselected count from pytest terminal output (JUnit does not record it).

    P1a-DEFAULT: read from the stdout tail ("collected 9 items / 2 deselected",
    "7 passed, 2 deselected in 0.1s"); the largest number wins. Worker code can
    only print a larger number, which makes its own check stricter.
    """
    return max((int(m) for m in _DESELECTED.findall(output or "")), default=0)
