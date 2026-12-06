"""Tests for orch.checks.junit: safe JUnit loading and per-runner normalization (§3.1, §8.1)."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch.checks.junit import (
    GENERIC,
    GOTESTSUM,
    JEST,
    NEXTEST,
    PYTEST,
    VITEST,
    CaseStatus,
    JUnitError,
    format_for_runner,
    parse_junit,
    pytest_deselected,
)

FIXTURES = Path(__file__).parent / "fixtures" / "junit"


def load(name: str) -> bytes:
    return (FIXTURES / name).read_bytes()


def statuses(report) -> dict[str, str]:
    return {c.id: c.status.value for c in report.cases}


# ---------------------------------------------------------------------------
# pytest


def test_pytest_xunit1_ids_statuses_and_counts():
    r = parse_junit(load("pytest_xunit1.xml"))
    assert r.format == PYTEST
    f = "tests/acceptance/test_search.py"
    assert statuses(r) == {
        f"{f}::test_rank_order": "passed",
        f"{f}::TestEmpty::test_empty": "passed",
        f"{f}::TestEmpty::TestNested::test_deep": "passed",
        f"{f}::test_param[a-1]": "passed",
        f"{f}::test_param[b-2]": "failed",
        f"{f}::test_skip": "skipped",
        f"{f}::test_xfail": "skipped",
        f"{f}::test_xpass_strict": "failed",
        f"{f}::test_setup_error": "error",
        # Inherited test: ``file`` is the base module, so the class guess rebuilds the node id.
        "tests/test_child.py::TestChild::test_inherited": "passed",
    }
    assert r.counts() == {
        "collected": 10,
        "passed": 5,
        "failed": 2,
        "errors": 1,
        "skipped": 2,
        "xfail": 1,
        "deselected": 0,
        "collection_errors": 0,
    }
    assert r.by_id[f"{f}::test_xfail"].xfail is True
    assert r.by_id[f"{f}::test_skip"].xfail is False
    assert r.by_id[f"{f}::test_xpass_strict"].xpass_strict is True
    assert r.by_id[f"{f}::test_param[b-2]"].xpass_strict is False
    assert r.by_id[f"{f}::test_param[b-2]"].message == "assert 2 == 3"
    assert r.skipped_total == 2


def test_pytest_xunit2_without_file_guesses_classes():
    r = parse_junit(load("pytest_xunit2.xml"))
    assert r.format == PYTEST
    assert sorted(statuses(r)) == [
        "tests/test_mod.py::TestA::test_method",
        "tests/test_mod.py::test_plain",
        "tests/unit/test_deep.py::TestOuter::TestInner::test_x[1.5]",
    ]


def test_pytest_collection_error_is_not_a_test():
    r = parse_junit(load("pytest_collect_error.xml"))
    assert r.collection_errors == ("tests/acceptance/test_search.py",)
    assert r.collected == 0
    assert r.counts()["collection_errors"] == 1


def test_pytest_deselected_from_output():
    out = "collected 9 items / 2 deselected / 7 selected\n....\n7 passed, 2 deselected in 0.12s\n"
    assert pytest_deselected(out) == 2
    assert pytest_deselected("3 passed in 0.1s") == 0
    assert pytest_deselected("") == 0


# ---------------------------------------------------------------------------
# jest, vitest, gotestsum, nextest


def test_jest():
    r = parse_junit(load("jest.xml"))
    assert r.format == JEST
    assert statuses(r) == {
        "src/search.test.js::search > ranks by score": "passed",
        "src/search.test.js::search > empty query": "failed",
        "src/search.test.js::search > todo later": "skipped",
        "src/util.test.js::util > trims": "passed",
    }
    assert r.collection_errors == ()


def test_jest_suite_error_is_collection_error():
    r = parse_junit(load("jest_suite_error.xml"))
    assert r.collection_errors == ("src/broken.test.js::Test suite failed to run",)
    assert statuses(r) == {"src/ok.test.js::ok > works": "passed"}


def test_vitest_with_file_load_failure():
    r = parse_junit(load("vitest.xml"))
    assert r.format == VITEST
    assert statuses(r) == {
        "src/math.test.ts::math > adds": "passed",
        "src/math.test.ts::math > subtracts": "failed",
        "src/math.test.ts::math > todo": "skipped",
    }
    assert r.collection_errors == ("src/broken.test.ts::src/broken.test.ts",)
    assert r.by_id["src/math.test.ts::math > subtracts"].message.startswith("expected 1 to be 2")


def test_gotestsum_with_build_failure():
    r = parse_junit(load("gotestsum.xml"))
    assert r.format == GOTESTSUM
    assert statuses(r) == {
        "example.com/search::TestRank": "passed",
        "example.com/search::TestRank/ties": "passed",
        "example.com/search::TestEmpty": "failed",
        "example.com/search::TestSlow": "skipped",
    }
    assert r.collection_errors == ("example.com/index::TestMain",)


def test_nextest_flaky_retry_counts_as_failed():
    r = parse_junit(load("nextest.xml"))
    assert r.format == NEXTEST
    assert statuses(r) == {
        "search::tests::rank_order": "passed",
        "search::tests::empty": "failed",
        "search::tests::sometimes": "failed",
        "search::integration::end_to_end": "passed",
    }
    assert r.by_id["search::tests::sometimes"].retried is True


def test_runner_hint_overrides_detection():
    data = b'<testsuite name="custom"><testcase classname="a.b" name="t" file="a/b.py"/></testsuite>'
    assert parse_junit(data).format == GENERIC
    assert statuses(parse_junit(data)) == {"a.b::t": "passed"}
    assert statuses(parse_junit(data, runner="pytest")) == {"a/b.py::t": "passed"}


@pytest.mark.parametrize(
    ("runner", "fmt"),
    [
        ("pytest", PYTEST),
        ("go", GOTESTSUM),
        ("cargo", NEXTEST),
        ("Vitest", VITEST),
        ("jest", JEST),
        ("x", None),
    ],
)
def test_format_for_runner(runner, fmt):
    assert format_for_runner(runner) == fmt


def test_duplicate_ids_keep_worst_status():
    data = (
        b'<testsuites name="jest tests"><testsuite>'
        b'<testcase classname="a.js" name="t"/>'
        b'<testcase classname="a.js" name="t"><failure>x</failure></testcase>'
        b'<testcase classname="a.js" name="t"><skipped/></testcase>'
        b"</testsuite></testsuites>"
    )
    r = parse_junit(data)
    assert r.collected == 1
    assert r.by_id["a.js::t"].status is CaseStatus.FAILED


def test_control_and_bidi_characters_are_dropped_from_ids():
    data = '<testsuite><testcase classname="a" name="t‮​x&#10;y"/></testsuite>'.encode()
    assert [c.id for c in parse_junit(data).cases] == ["a::txy"]


def test_empty_suite():
    r = parse_junit(b'<?xml version="1.0"?><testsuites/>')
    assert r.collected == 0 and r.collection_errors == ()


# ---------------------------------------------------------------------------
# Refusals (untrusted input)

BILLION_LAUGHS = b"""<?xml version="1.0"?>
<!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;&lol;">]>
<testsuites><testsuite><testcase classname="a" name="&lol2;"/></testsuite></testsuites>"""

XXE = b"""<?xml version="1.0"?>
<!DOCTYPE t [<!ENTITY x SYSTEM "file:///etc/passwd">]>
<testsuite><testcase classname="a" name="&x;"/></testsuite>"""


@pytest.mark.parametrize(
    "data",
    [
        BILLION_LAUGHS,
        XXE,
        b'<!doctype testsuite><testsuite name="x"/>',
        b'<testsuite name="x"><!ENTITY y "z"></testsuite>',
    ],
)
def test_refuses_dtd_and_entities(data):
    with pytest.raises(JUnitError, match="DTD"):
        parse_junit(data)


def test_refuses_oversize():
    data = b"<testsuite>" + b" " * 100 + b"</testsuite>"
    with pytest.raises(JUnitError, match="너무 큼"):
        parse_junit(data, max_bytes=50)
    assert parse_junit(data, max_bytes=len(data)).collected == 0


@pytest.mark.parametrize(
    "data",
    [
        '<?xml version="1.0" encoding="UTF-16"?><testsuite/>'.encode("utf-16"),
        b'<?xml version="1.0" encoding="ISO-8859-1"?><testsuite name="\xe9"/>',
        b'<?xml version="1.0" encoding="latin-1"?><testsuite name="x"/>',
        b'<testsuite name="\xff\xfe"/>',
    ],
)
def test_refuses_non_utf8(data):
    with pytest.raises(JUnitError, match="UTF-8"):
        parse_junit(data)


def test_utf8_bom_is_accepted():
    body = b'<?xml version="1.0" encoding="UTF-8"?><testsuite><testcase classname="a" name="t"/></testsuite>'
    data = b"\xef\xbb\xbf" + body
    assert parse_junit(data).collected == 1


@pytest.mark.parametrize("data", [b"", b"not xml", b"<testsuite>", b"<html><body/></html>"])
def test_refuses_malformed_or_foreign(data):
    with pytest.raises(JUnitError):
        parse_junit(data)
