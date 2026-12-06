"""done_criteria: JUnit flag injection and the pass/red/baseline/flaky rules.

- §3.1 v4: the card never names a JUnit output path. The manager adds the
  runner's output flag at run time, pointing at a path nobody can guess
  (``random_junit_path``). A card that already names an output path is refused.
- §3.1: exit 0 alone is not enough. JUnit decides: test count, failures, and
  skip + xfail + deselect against ``expect``, and the acceptance test ids.
- §3.2 item 6: red check before a test card is pinned.
- §8.1 item 4: full tests on the candidate against the base SHA.
- §5 (v4): flaky tests.

Pure functions; nothing here runs a process.
"""

from __future__ import annotations

import posixpath
import re
import secrets
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from typing import Literal

from orch.checks.junit import GOTESTSUM, JEST, NEXTEST, PYTEST, VITEST, CaseResult, CaseStatus, JUnitReport
from orch.model import DoneCriterion

#: Where R2 puts JUnit files (a tmpfs owned by the test user, orch.runners.docker).
DEFAULT_JUNIT_DIR = "/out"
#: How many ids a reason lists before "외 N개".
_LIST_IDS = 5

_ENV_KEY = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


class CriterionRefused(ValueError):
    """The criterion cannot be run as written. ``str(e)`` is Korean, for the person."""


@dataclass(frozen=True, kw_only=True)
class CommandPlan:
    """One command for R2: argv (never a shell string), extra env, JUnit path in the container."""

    argv: tuple[str, ...]
    env: dict[str, str] = field(default_factory=dict)
    junit_path: str
    #: JUnit format name for ``parse_junit(runner=...)``.
    runner: str = ""

    def __post_init__(self) -> None:
        if not self.argv or not all(isinstance(a, str) and a and "\0" not in a for a in self.argv):
            raise ValueError("argv must be a non-empty sequence of non-empty strings without NUL")
        object.__setattr__(self, "argv", tuple(self.argv))
        for k, v in self.env.items():
            if not _ENV_KEY.match(k) or not isinstance(v, str) or "\0" in v:
                raise ValueError(f"bad env entry {k!r}")
        if not posixpath.isabs(self.junit_path) or "\0" in self.junit_path:
            raise ValueError("junit_path must be an absolute container path")


def random_junit_path(dir: str = DEFAULT_JUNIT_DIR) -> str:
    """A JUnit path that cannot be guessed before the run (§3.1 v4): 128 random bits."""
    if not posixpath.isabs(dir):
        raise ValueError("dir must be an absolute container path")
    return posixpath.join(dir, f"junit-{secrets.token_hex(16)}.xml")


# ---------------------------------------------------------------------------
# Injection

_RUNNER_KIND = {
    "pytest": PYTEST,
    "vitest": VITEST,
    "jest": JEST,
    "go": GOTESTSUM,
    "gotestsum": GOTESTSUM,
    "cargo": NEXTEST,
    "nextest": NEXTEST,
    "cargo-nextest": NEXTEST,
}


def _has_flag(argv: Sequence[str], names: Iterable[str]) -> str | None:
    """First argv entry that is one of ``names`` or ``name=...`` (also ``name.x=...``)."""
    names = tuple(names)
    for a in argv:
        if a == "--":
            break
        for n in names:
            if a == n or a.startswith(n + "=") or a.startswith(n + "."):
                return a
    return None


def _pytest_ini_override(argv: Sequence[str]) -> str | None:
    """A card-supplied ``-o junit_*`` / ``--override-ini=junit_*``."""
    for i, a in enumerate(argv):
        if a == "--":
            break
        value = None
        if a in ("-o", "--override-ini") and i + 1 < len(argv):
            value = argv[i + 1]
        elif a.startswith("--override-ini="):
            value = a.split("=", 1)[1]
        elif a.startswith("-o") and len(a) > 2:
            value = a[2:]
        if value is not None and value.strip().startswith("junit_"):
            return a
    return None


def _before_dashdash(argv: Sequence[str], extra: Sequence[str]) -> tuple[str, ...]:
    """Insert ``extra`` before the first ``--`` (runner options end there), else append."""
    argv = list(argv)
    if "--" in argv:
        i = argv.index("--")
        return tuple(argv[:i] + list(extra) + argv[i:])
    return tuple(argv + list(extra))


def _refuse_output(flag: str | None) -> None:
    if flag:
        raise CriterionRefused(
            f"카드가 결과 파일 옵션을 직접 적었습니다 ({flag[:60]}). 결과 경로는 관리 프로그램이 정합니다"
        )


def inject_junit(criterion: DoneCriterion, junit_path: str) -> CommandPlan:
    """Add the runner's JUnit output flag (and env) for ``junit_path``.

    Raises ``CriterionRefused`` when the runner is unsupported or the card
    already controls the output.
    """
    argv = tuple(criterion.argv)
    if not argv:
        raise CriterionRefused("done_criteria의 argv가 비어 있습니다")
    kind = _RUNNER_KIND.get(criterion.runner.strip().lower())
    exe = posixpath.basename(argv[0])

    if kind == PYTEST:
        _refuse_output(_has_flag(argv, ("--junitxml", "--junit-xml", "--junitprefix", "--junit-prefix")))
        _refuse_output(_pytest_ini_override(argv))
        # xunit1 keeps the testcase ``file`` attribute, so ids are exact node ids
        # (orch.checks.junit). P1a-DEFAULT. ``-p no:cacheprovider``: no --lf state, no cache writes.
        extra = [f"--junitxml={junit_path}", "-o", "junit_family=xunit1", "-p", "no:cacheprovider"]
        # P1a-DEFAULT (§8.1 item 1): the tree must not load code into the runner at startup.
        # PYTEST_DISABLE_PLUGIN_AUTOLOAD: pytest imports no ``pytest11`` entry point of a
        # *.dist-info in the tree. A plugin the image needs is named with ``-p NAME`` in the
        # base tree's protected pytest config (addopts, changed only by a plan card); a card's
        # argv may only hold ``-p no:NAME`` (orch.cards). The non-executing check treats the
        # modules such a ``-p`` names like the runner's own (orch.protected.is_shadow_module).
        # PYTHONSAFEPATH is deliberately not set: flat repos import root modules only because
        # ``python -m pytest`` (the R2 image's wrapper) puts the tree root on sys.path, and it
        # would reach test subprocesses (``python -m pkg``, ``python script.py``) too. A root
        # module that shadows the runner or the stdlib is refused before R2 instead
        # (orch.protected.is_import_hijack).
        env = {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"}
        return CommandPlan(argv=_before_dashdash(argv, extra), env=env, junit_path=junit_path, runner=PYTEST)

    if kind == VITEST:
        _refuse_output(_has_flag(argv, ("--outputFile",)))
        # Per-reporter output (cac dot notation) so a card reporter cannot share the path.
        extra = ["--reporter=default", "--reporter=junit", f"--outputFile.junit={junit_path}"]
        # P1a-DEFAULT: CI=true, so missing snapshots fail instead of being written.
        return CommandPlan(
            argv=_before_dashdash(argv, extra), env={"CI": "true"}, junit_path=junit_path, runner=VITEST
        )

    if kind == JEST:
        _refuse_output(_has_flag(argv, ("--outputFile",)))
        extra = ["--ci", "--reporters=default", "--reporters=jest-junit"]
        env = {
            # jest-junit reads env last, so it wins over package.json and reporter options.
            "JEST_JUNIT_OUTPUT_FILE": junit_path,
            # Stable ids "file::describe > test" (same shape as vitest). P1a-DEFAULT.
            "JEST_JUNIT_CLASSNAME": "{filepath}",
            "JEST_JUNIT_TITLE": "{classname} {title}",
            "JEST_JUNIT_ANCESTOR_SEPARATOR": " > ",
            # A suite that fails to load shows up as <error> instead of vanishing.
            "JEST_JUNIT_REPORT_TEST_SUITE_ERRORS": "true",
            "CI": "true",
        }
        return CommandPlan(argv=_before_dashdash(argv, extra), env=env, junit_path=junit_path, runner=JEST)

    if kind == GOTESTSUM:
        if exe != "gotestsum":
            # P1a-DEFAULT: plain `go test` writes no JUnit; gotestsum is required.
            raise CriterionRefused(
                "go test는 JUnit을 쓰지 못합니다. gotestsum -- <go test 인자> 형태로 적어 주세요"
            )
        _refuse_output(
            _has_flag(argv, ("--junitfile", "--junitfile-testsuite-name", "--junitfile-testcase-classname"))
        )
        # gotestsum flags must come before its own `--`; right after the executable is safe.
        return CommandPlan(
            argv=(argv[0], "--junitfile", junit_path, *argv[1:]), junit_path=junit_path, runner=GOTESTSUM
        )

    if kind == NEXTEST:
        # cargo nextest takes the JUnit path only from a config file (profile.<name>.junit.path,
        # repo .config/nextest.toml or --tool-config-file); no flag or env sets it.
        # P1a-DEFAULT: refused. Support needs a manager-written tool config in /out.
        raise CriterionRefused("cargo nextest는 JUnit 경로를 설정 파일로만 받아 P1a에서는 쓸 수 없습니다")

    raise CriterionRefused(f"지원하지 않는 테스트 러너입니다: {criterion.runner[:40]}")


# ---------------------------------------------------------------------------
# Matching test ids


def _strip_params(tid: str) -> str:
    """``a.py::test_x[1-2]`` -> ``a.py::test_x`` (only a trailing bracket on the last segment)."""
    head, sep, last = tid.rpartition("::")
    if last.endswith("]") and "[" in last:
        last = last[: last.index("[")]
    return head + sep + last


def match_test_ids(required: str, report: JUnitReport) -> list[CaseResult]:
    """Cases a required (acceptance) test id refers to.

    P1a-DEFAULT matching: the exact normalized id, or a ``::``-suffix of it
    (``test_rank_order`` matches ``tests/test_search.py::test_rank_order``),
    with or without pytest parameters. Every match must satisfy the rule, so a
    short id that matches several tests is held to all of them.
    """
    exact = report.by_id.get(required)
    if exact is not None:
        return [exact]
    want = required.strip()
    if not want:
        return []
    out = []
    for case in report.cases:
        for cand in (case.id, _strip_params(case.id)):
            if cand == want or cand.endswith("::" + want):
                out.append(case)
                break
    return out


def _ids(ids: Sequence[str]) -> str:
    shown = ", ".join(ids[:_LIST_IDS])
    return shown + (f" 외 {len(ids) - _LIST_IDS}개" if len(ids) > _LIST_IDS else "")


_STATUS_KO = {
    CaseStatus.PASSED: "통과",
    CaseStatus.FAILED: "실패",
    CaseStatus.ERROR: "오류",
    CaseStatus.SKIPPED: "건너뜀",
}


# ---------------------------------------------------------------------------
# Pass rule (§3.1, §8.1 item 3)


@dataclass(frozen=True, kw_only=True)
class CriterionResult:
    passed: bool
    reasons_ko: tuple[str, ...]
    counts: dict[str, int]


def evaluate(
    criterion: DoneCriterion,
    report: JUnitReport | None,
    *,
    required_test_ids: Sequence[str] = (),
    exit_code: int | None = None,
) -> CriterionResult:
    """Did this run meet ``criterion.expect`` and the required (acceptance) ids?

    P1a-DEFAULTs: ``tests_min`` counts tests that ran (passed, failed, error),
    not skipped ones; ``failed`` bounds failed + error; any collection error
    fails; a non-zero ``exit_code`` with no failure in the JUnit fails.
    """
    if report is None:
        return CriterionResult(passed=False, reasons_ko=("JUnit 결과가 없습니다",), counts={})
    exp = criterion.expect
    reasons: list[str] = []
    ran = report.passed + report.failed + report.errors
    bad = [c.id for c in report.cases if c.status in (CaseStatus.FAILED, CaseStatus.ERROR)]

    if report.collection_errors:
        reasons.append(f"테스트를 불러오지 못한 파일이 있습니다: {_ids(report.collection_errors)}")
    if ran < exp.tests_min:
        reasons.append(f"실행된 테스트가 {ran}개로 최소 {exp.tests_min}개보다 적습니다")
    if len(bad) > exp.failed:
        reasons.append(f"실패한 테스트가 {len(bad)}개로 허용 {exp.failed}개를 넘습니다: {_ids(bad)}")
    if report.skipped_total > exp.skipped:
        reasons.append(
            f"건너뛴 테스트가 {report.skipped_total}개로 허용 {exp.skipped}개를 넘습니다 "
            f"(skip {report.skipped - report.xfail}, xfail {report.xfail}, deselect {report.deselected})"
        )
    missing, not_passed = [], []
    for rid in required_test_ids:
        matches = match_test_ids(rid, report)
        if not matches:
            missing.append(rid)
        not_passed += [
            f"{c.id} ({_STATUS_KO[c.status]})" for c in matches if c.status is not CaseStatus.PASSED
        ]
    if missing:
        reasons.append(f"수락 테스트가 수집되지 않았습니다: {_ids(missing)}")
    if not_passed:
        reasons.append(f"수락 테스트가 통과하지 못했습니다: {_ids(not_passed)}")
    if exit_code not in (None, 0) and not bad and not report.collection_errors:
        reasons.append(f"테스트 명령이 종료 코드 {exit_code}로 끝났는데 실패 기록이 없습니다")

    counts = report.counts() | {"ran": ran}
    return CriterionResult(passed=not reasons, reasons_ko=tuple(reasons), counts=counts)


# ---------------------------------------------------------------------------
# Red check (§3.2 item 6)


@dataclass(frozen=True, kw_only=True)
class RedResult:
    ok: bool
    reasons_ko: tuple[str, ...]
    counts: dict[str, int]


def red_check(
    criterion: DoneCriterion, report: JUnitReport | None, required_test_ids: Sequence[str]
) -> RedResult:
    """Tests of a test card, run on the base SHA, must collect cleanly and fail.

    Rejects: no JUnit, any collection error, fewer than ``tests_min`` collected,
    no required ids, a required id not collected, or a required test that
    passes (vacuous), is skipped/xfail, errors outside its body (setup), or
    "fails" only as a strict xfail that passed.
    P1a-DEFAULT: a setup error is not red; the test body has to run and fail.
    """
    if report is None:
        return RedResult(ok=False, reasons_ko=("JUnit 결과가 없습니다",), counts={})
    reasons: list[str] = []
    if report.collection_errors:
        reasons.append(
            f"테스트를 불러오지 못한 파일이 있습니다 (문법·임포트 오류): {_ids(report.collection_errors)}"
        )
    if report.collected < criterion.expect.tests_min:
        reasons.append(
            f"수집된 테스트가 {report.collected}개로 최소 {criterion.expect.tests_min}개보다 적습니다"
        )
    if not required_test_ids:
        reasons.append("확인할 수락 test_id가 없습니다")
    missing, vacuous, skipped, setup, fake = [], [], [], [], []
    for rid in required_test_ids:
        matches = match_test_ids(rid, report)
        if not matches:
            missing.append(rid)
        for c in matches:
            if c.status is CaseStatus.PASSED:
                vacuous.append(c.id)
            elif c.status is CaseStatus.SKIPPED:
                skipped.append(c.id)
            elif c.status is CaseStatus.ERROR:
                setup.append(c.id)
            elif c.xpass_strict:
                fake.append(c.id)
    if missing:
        reasons.append(f"수집되지 않은 테스트: {_ids(missing)}")
    if vacuous:
        reasons.append(f"구현 전인데 이미 통과하는 테스트 (공허한 테스트): {_ids(vacuous)}")
    if skipped:
        reasons.append(f"건너뛰거나 xfail로 표시된 테스트: {_ids(skipped)}")
    if setup:
        reasons.append(f"테스트 본문이 아니라 준비 단계에서 오류가 난 테스트: {_ids(setup)}")
    if fake:
        reasons.append(f"strict xfail 표시로만 실패한 테스트: {_ids(fake)}")
    return RedResult(ok=not reasons, reasons_ko=tuple(reasons), counts=report.counts())


# ---------------------------------------------------------------------------
# Baseline (§8.1 item 4)


def compare_with_baseline(base: JUnitReport, cand: JUnitReport) -> list[str]:
    """Reasons the candidate's full test run is worse than the base SHA's (empty: fine).

    Every test passing on base must be collected and pass on the candidate, and
    skip + xfail + deselect must not grow.
    """
    reasons: list[str] = []
    base_pass = sorted(c.id for c in base.cases if c.status is CaseStatus.PASSED)
    cand_by_id = cand.by_id
    missing = [t for t in base_pass if t not in cand_by_id]
    broken = [
        f"{t} ({_STATUS_KO[cand_by_id[t].status]})"
        for t in base_pass
        if t in cand_by_id and cand_by_id[t].status is not CaseStatus.PASSED
    ]
    if cand.collection_errors:
        reasons.append(f"테스트를 불러오지 못한 파일이 있습니다: {_ids(cand.collection_errors)}")
    if missing:
        reasons.append(f"기준에서 통과하던 테스트가 사라졌습니다: {_ids(missing)}")
    if broken:
        reasons.append(f"기준에서 통과하던 테스트가 통과하지 못합니다: {_ids(broken)}")
    if cand.skipped_total > base.skipped_total:
        reasons.append(
            f"건너뛴 테스트(skip·xfail·deselect)가 "
            f"{base.skipped_total}개에서 {cand.skipped_total}개로 늘었습니다"
        )
    return reasons


# ---------------------------------------------------------------------------
# Flaky tests (§5 v4)

FlakyDecision = Literal["task_fail", "flaky", "pass"]
#: Runs per SHA: the failing run plus two reruns (§5).
FLAKY_RUNS = 3


def _is_pass(status: object) -> bool:
    return str(status) == CaseStatus.PASSED.value


def flaky_decision(
    test_id: str,
    *,
    is_acceptance: bool,
    base_runs: Sequence[CaseStatus | str | None],
    cand_runs: Sequence[CaseStatus | str | None],
) -> FlakyDecision:
    """§5 v4: a failed test is rerun twice on the same SHA.

    - every candidate run passed: ``pass``
    - every candidate run failed: ``task_fail`` (plain failure)
    - mixed on the candidate:
      - the card's own acceptance test: ``task_fail``, never flaky
      - base ran it 3 times and it passed 3/3: ``task_fail`` (regression the
        candidate introduced)
      - base ran it 3 times with mixed results: ``flaky`` (quarantine, not a task failure)
      - anything else (new test, fewer than 3 base runs, failing 3/3 on base):
        ``task_fail``. P1a-DEFAULT: only the case §5 names is flaky.

    Any status other than passed (failed, error, skipped, None for "not
    collected") counts as not passing. ``test_id`` is for the caller's record.
    """
    del test_id
    cand_pass = [_is_pass(s) for s in cand_runs]
    if not cand_pass:
        raise ValueError("cand_runs is empty")
    if all(cand_pass):
        return "pass"
    if not any(cand_pass) or is_acceptance:
        return "task_fail"
    base_pass = [_is_pass(s) for s in base_runs]
    if len(base_pass) >= FLAKY_RUNS and any(base_pass) and not all(base_pass):
        return "flaky"
    return "task_fail"
