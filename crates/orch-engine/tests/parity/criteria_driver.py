"""Python side of the done_criteria parity test (crates/orch-engine/tests/criteria_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- JUnit flag injection (``inject_junit``): the command plan, the refusal text or a ValueError;
- test id matching, the pass rule, the red check, the baseline comparison and the flaky
  decision, on generated JUnit reports, with the reference's Korean reasons and counts.

Usage: python3 -I criteria_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch.checks import criteria as cr  # noqa: E402
from orch.checks.junit import CaseResult, CaseStatus, JUnitReport  # noqa: E402
from orch.model import DoneCriterion, Expect  # noqa: E402

# A planned difference: the reference takes a bracket at the end of any title for the parameters
# of pytest. In a file of another language it is part of the title.
reference_strip = cr._strip_params
cr._strip_params = lambda tid: tid if tid.partition("::")[0].endswith(".ts") else reference_strip(tid)

rng = random.Random(20261212)

# ---------------------------------------------------------------------------
# Injection

RUNNERS = [
    "pytest",
    " PyTest ",
    "PYTEST\n",
    "vitest",
    "jest",
    "go",
    "gotestsum",
    "Go",
    "cargo",
    "nextest",
    "cargo-nextest",
    "mocha",
    "",
    "py test",
    "Karma",
    "runner-with-a-long-name-" + "x" * 50,
    "테스트" * 20,
]
EXES = ["pytest", "python", "/usr/bin/gotestsum", "gotestsum", "go", "npx", "vitest", "jest", "./x/gotestsum"]
ARGS = [
    "-q",
    "-x",
    "tests",
    "--",
    "-k",
    "test_a",
    "--junitxml=/tmp/x.xml",
    "--junitxml",
    "--junit-xml=a",
    "--junitprefix=p",
    "--junit-prefix",
    "--junitxmlx",
    "--junitxml.foo=1",
    "-o",
    "junit_family=legacy",
    "  junit_suite_name=x",
    "-ojunit_x=1",
    "-oconsole_output_style=classic",
    "--override-ini",
    "--override-ini=junit_logging=all",
    "--override-ini=addopts=",
    "-p",
    "no:randomly",
    "--outputFile=r.xml",
    "--outputFile.junit=r.xml",
    "--outputFilex",
    "--junitfile",
    "out.xml",
    "--junitfile-testsuite-name=short",
    "--junitfile-testcase-classname=x",
    "./...",
    "-run",
    "TestA",
    "test",
    "run",
    "",
    "a\0b",
    "é́",
    "--reporter=dot",
    "--format",
    "x" * 70,
    "--junitxml=" + "테" * 70,
]
JUNIT_PATHS = ["/out/junit-abc.xml", "/out/a b.xml", "rel/j.xml", "/out/a\0b.xml", "/", ""]


def inject_case() -> list:
    runner = rng.choice(RUNNERS) if rng.random() < 0.5 else rng.choice(["pytest", "vitest", "jest", "go"])
    argv = (
        []
        if rng.random() < 0.03
        else [rng.choice(EXES)] + [rng.choice(ARGS) for _ in range(rng.randrange(0, 7))]
    )
    path = rng.choice(JUNIT_PATHS) if rng.random() < 0.2 else "/out/junit-0123.xml"
    crit = DoneCriterion(runner=runner, argv=tuple(argv), expect=Expect())
    try:
        plan = cr.inject_junit(crit, path)
        result = {
            "plan": {
                "argv": list(plan.argv),
                "env": [[k, v] for k, v in plan.env.items()],
                "junit_path": plan.junit_path,
                "runner": plan.runner,
            }
        }
    except cr.CriterionRefused as e:
        result = {"refused": str(e)}
    except ValueError:
        result = {"value_error": True}
    return [runner, argv, path, result]


inject_cases = [inject_case() for _ in range(4000)]

# ---------------------------------------------------------------------------
# Reports

FILES = ["tests/test_a.py", "tests/test_b.py", "pkg/x.test.ts", "a"]
NAMES = ["test_a", "test_b", "test_rank_order", "TestX::test_y", "describe > it works", "t"]
# No parameter with "::" in it: the reference does not cut such a one off, the engine does on purpose
# (criteria.rs, strip_params, has its own test for that).
PARAMS = ["", "", "", "[1-2]", "[x]", "[", "]"]
STATUSES = list(CaseStatus)


def test_id() -> str:
    r = rng.random()
    if r < 0.1:
        return rng.choice(NAMES) + rng.choice(PARAMS)
    if r < 0.15:  # one colon: not a node id separator
        return f"{rng.choice(FILES)}:{rng.choice(NAMES)}"
    return f"{rng.choice(FILES)}::{rng.choice(NAMES)}{rng.choice(PARAMS)}"


def report(ids: list[str] | None = None) -> JUnitReport:
    chosen = ids if ids is not None else [test_id() for _ in range(rng.randrange(0, 9))]
    cases = {}
    for tid in chosen:
        status = rng.choice(STATUSES) if rng.random() < 0.35 else CaseStatus.PASSED
        xfail = status is CaseStatus.SKIPPED and rng.random() < 0.3
        xpass = status is CaseStatus.FAILED and rng.random() < 0.25
        cases[tid] = CaseResult(id=tid, status=status, xfail=xfail, xpass_strict=xpass, retried=False)
    errors = tuple(rng.choice(FILES) for _ in range(rng.choice([0] * 9 + [1, 2, 7])))
    return JUnitReport(
        format="pytest",
        cases=tuple(cases[k] for k in sorted(cases)),
        collection_errors=errors,
        deselected=rng.choice([0, 0, 0, 1, 3]),
    )


def report_json(rep: JUnitReport | None) -> dict | None:
    if rep is None:
        return None
    return {
        "cases": [[c.id, str(c.status), c.xfail, c.xpass_strict] for c in rep.cases],
        "collection_errors": list(rep.collection_errors),
        "deselected": rep.deselected,
    }


def required(rep: JUnitReport) -> list[str]:
    out = []
    for _ in range(rng.choice([0, 1, 1, 2, 3, 7])):
        r = rng.random()
        if r < 0.4 and rep.cases:
            out.append(rng.choice(rep.cases).id)
        elif r < 0.6:
            out.append(rng.choice(NAMES))
        elif r < 0.7:
            out.append(rng.choice(["", "  ", " test_a ", "::test_a", "test_x[1-2]"]))
        else:
            out.append(test_id())
    return out


def expect() -> Expect:
    return Expect(
        tests_min=rng.choice([0, 1, 1, 2, 4, -1]),
        failed=rng.choice([0, 0, 1, 2]),
        skipped=rng.choice([0, 0, 1, 3]),
    )


def maybe(rep: JUnitReport) -> JUnitReport | None:
    return None if rng.random() < 0.03 else rep


match_cases = []
for _ in range(2000):
    rep = report()
    for rid in required(rep) or [test_id()]:
        match_cases.append([report_json(rep), rid, [c.id for c in cr.match_test_ids(rid, rep)]])

evaluate_cases = []
for _ in range(3000):
    rep = maybe(report())
    exp = expect()
    crit = DoneCriterion(runner="pytest", argv=("pytest",), expect=exp)
    req = required(rep) if rep else []
    code = rng.choice([None, None, None, 0, 0, 0, 1, 2, -9])
    res = cr.evaluate(crit, rep, required_test_ids=req, exit_code=code)
    evaluate_cases.append(
        [
            report_json(rep),
            [exp.tests_min, exp.failed, exp.skipped],
            req,
            code,
            {"passed": res.passed, "reasons": list(res.reasons_ko), "counts": res.counts},
        ]
    )

red_cases = []
for _ in range(3000):
    rep = maybe(report())
    exp = expect()
    crit = DoneCriterion(runner="pytest", argv=("pytest",), expect=exp)
    req = required(rep) if rep else []
    res = cr.red_check(crit, rep, req)
    red_cases.append(
        [
            report_json(rep),
            [exp.tests_min, exp.failed, exp.skipped],
            req,
            {"ok": res.ok, "reasons": list(res.reasons_ko), "counts": res.counts},
        ]
    )

baseline_cases = []
for _ in range(3000):
    base = report()
    ids = [c.id for c in base.cases if rng.random() < 0.8] + [test_id() for _ in range(rng.randrange(0, 3))]
    cand = report(ids)
    baseline_cases.append([report_json(base), report_json(cand), cr.compare_with_baseline(base, cand)])

RUN_STATUSES = [*STATUSES, None, CaseStatus.PASSED, CaseStatus.FAILED]
flaky_cases = []
for _ in range(3000):
    base = [rng.choice(RUN_STATUSES) for _ in range(rng.randrange(0, 5))]
    cand = [rng.choice(RUN_STATUSES) for _ in range(rng.randrange(1, 4))]
    acc = rng.random() < 0.3
    got = cr.flaky_decision("t", is_acceptance=acc, base_runs=base, cand_runs=cand)
    flaky_cases.append([acc, [s and str(s) for s in base], [s and str(s) for s in cand], got])

json.dump(
    {
        "inject": inject_cases,
        "match": match_cases,
        "evaluate": evaluate_cases,
        "red": red_cases,
        "baseline": baseline_cases,
        "flaky": flaky_cases,
    },
    sys.stdout,
)
