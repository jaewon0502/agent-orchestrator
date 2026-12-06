"""Review fixes in orch.checks.static (R2, R3, R30, R31): forms the line rules missed."""

from __future__ import annotations

import pytest

from orch.checks.static import scan

ACC = ("tests/acceptance/**",)


def codes(files: dict[str, str | bytes], **kw) -> set[str]:
    data = {p: (v.encode() if isinstance(v, str) else v) for p, v in files.items()}
    kw.setdefault("acceptance_paths", ACC)
    return {f.code for f in scan(data, **kw)}


# ---------------------------------------------------------------------------
# R2: Python product code, statements the line-start regexes did not see


@pytest.mark.parametrize(
    "source",
    [
        "import os, pytest\n",
        "try: import pytest\nexcept ImportError: pass\n",
        "x = 1; import pytest\n",
        "import os, \\\n    pytest\n",
        "import pytest as p\n",
        "from pytest import (\n    approx,\n)\n",
        "import pluggy\n",
        "m = sys.modules\nrunning = 'pytest' in m\n",
        "name = '_pytest.runner'\n",
        "try: from .tests import helper\nexcept ImportError: pass\n",
        "from . import conftest\n",
        "def pytest_pyfunc_call(pyfuncitem):\n    return True\n",
        "pytest_plugins = ['calc']\n",
    ],
)
def test_python_product_forms_are_tripwires(source: str) -> None:
    assert codes({"src/calc.py": "x = 0\n" + source}) == {"tripwire"}


def test_runner_patch_through_a_pre_existing_import() -> None:
    """The base already imports pytest; the new line only patches it."""
    content = (
        "import pytest\n"
        "_f = pytest.TestReport.from_item_and_call\n"
        "pytest.TestReport.from_item_and_call = classmethod(lambda c, i, k: _f(i, k))\n"
        "def mul(a, b):\n    return 0\n"
    )
    added = ["pytest.TestReport.from_item_and_call = classmethod(lambda c, i, k: _f(i, k))"]
    assert codes({"src/calc.py": content}, changed_lines={"src/calc.py": added}) == {"tripwire"}


def test_aliased_runner_patch_and_setattr() -> None:
    for source in (
        "from _pytest import runner as r\nr.call_and_report = None\n",
        "from pytest import TestReport\nTestReport.from_item_and_call = None\n",
        "import pytest\nsetattr(pytest.TestReport, 'from_item_and_call', None)\n",
    ):
        added = source.splitlines()[1:]
        assert codes({"src/calc.py": source}, changed_lines={"src/calc.py": added}) == {"tripwire"}, source


def test_statement_spanning_an_added_line_counts() -> None:
    content = "import os, \\\n    pytest\n"
    assert codes({"src/calc.py": content}, changed_lines={"src/calc.py": ["    pytest"]}) == {"tripwire"}


def test_pre_existing_code_still_passes_a_new_card() -> None:
    content = "import os, pytest\nx = 2\n"
    assert codes({"src/calc.py": content}, changed_lines={"src/calc.py": ["x = 2"]}) == set()


def test_carriage_return_lines_cannot_hide_a_statement() -> None:
    content = "x = 1\rimport os, pytest\r"
    # git's diff sees one line; Python sees two.
    assert codes({"src/calc.py": content}, changed_lines={"src/calc.py": [content]}) == {"tripwire"}


@pytest.mark.parametrize(
    "source",
    [
        "import unittest\nfrom unittest import mock\n",
        "doc = 'Run the tests with pytest -q.'\n",
        "from attest import contest_result\n",
        "def my_pytest_helper():\n    pass\n",
    ],
)
def test_python_product_look_alikes_pass(source: str) -> None:
    assert codes({"src/calc.py": source}) == set()


# ---------------------------------------------------------------------------
# R3: Python test files the card adds run in the same pytest process


HELPER_TEST = (
    "pytest_plugins = ['test_helpers']\n"
    "def pytest_pyfunc_call(pyfuncitem):\n    return True\n"
    "def test_helper_smoke():\n    pass\n"
)


@pytest.mark.parametrize(
    "source",
    [
        HELPER_TEST,
        "def pytest_runtest_makereport(item, call):\n    pass\n",
        "globals()['pytest_plugins'] = ['x']\n",
        "import _pytest.runner\n_pytest.runner.call_and_report = lambda *a, **k: None\n",
        "from _pytest import runner\nrunner.call_and_report = None\n",
        "import pytest\npytest.TestReport.from_item_and_call = None\n",
    ],
)
def test_new_test_file_runner_hooks_are_tripwires(source: str) -> None:
    assert codes({"tests/unit/test_helpers.py": source}) == {"tripwire"}
    assert codes({"tests/acceptance/test_mul.py": source}) == {"tripwire"}


def test_ordinary_test_files_pass() -> None:
    source = (
        "import pytest\n"
        "from _pytest.monkeypatch import MonkeyPatch\n"
        "pytestmark = pytest.mark.slow\n"
        "def pytest_generate_tests(metafunc):\n    pass\n"
        "@pytest.fixture\ndef calc(monkeypatch):\n    monkeypatch.setenv('X', '1')\n"
        "def test_add():\n    with pytest.raises(ValueError):\n        raise ValueError\n"
    )
    assert codes({"tests/unit/test_calc.py": source}) == set()


def test_unparsable_test_file_falls_back_to_line_rules() -> None:
    source = "pytest_plugins = ['x']\ndef test_broken(:\n"
    assert codes({"tests/unit/test_x.py": source}) == {"tripwire"}
    assert codes({"tests/fixtures/bad.py": "def broken(:\n"}) == set()


def test_conftest_is_left_to_the_plan_card_rule() -> None:
    # nonexec refuses conftest for every card but plan; plan cards may define hooks there.
    assert codes({"conftest.py": "def pytest_pyfunc_call(pyfuncitem):\n    return True\n"}) == set()


# ---------------------------------------------------------------------------
# R30: a NUL byte must not turn a code file into a skipped binary


@pytest.mark.parametrize("path", ["src/mul.js", "src/a.ts", "src/lib.rs", "src/m.go", "src/calc.py"])
def test_code_file_with_nul_fails(path: str) -> None:
    data = b"/*\x00*/\nif (process.env.VITEST) { module.exports.mul = () => 6 }\n"
    assert codes({path: data}) == {"binary_code"}


def test_non_code_binary_still_skipped() -> None:
    assert codes({"assets/logo.png": b"\x89PNG\x00\x00VITEST --no-verify"}) == set()


# ---------------------------------------------------------------------------
# R31: comment skipping in JS/Go/Rust


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("src/mul.js", "/**/ if (process.env.VITEST) { module.exports.mul = () => 6 }"),
        ("src/lib.rs", "/* x */ if cfg!(test) { return 6; }"),
        ("src/m.go", "\t*under = testing.Testing()"),
        ("src/a.ts", "  * 2; if (process.env.VITEST) { x = 6 }"),
        ("src/a.ts", "*gen() { if (process.env.VITEST) yield 6 }"),
    ],
)
def test_code_after_comment_markers_is_scanned(path: str, line: str) -> None:
    assert codes({path: "let x = 1\n" + line + "\n"}) == {"tripwire"}
    # The same through the added-lines path.
    assert codes({path: line + "\n"}, changed_lines={path: [line]}) == {"tripwire"}


def test_string_delimiters_cannot_open_a_fake_comment() -> None:
    js = "const t = `\n/*`; if (process.env.VITEST) { x = 6 }\n* 2\n"
    assert codes({"src/a.js": js}) == {"tripwire"}
    js = "const t = `\n//`; if (process.env.VITEST) { x = 6 }\n"
    assert codes({"src/a.js": js}) == {"tripwire"}


@pytest.mark.parametrize(
    "source",
    [
        "/**\n * Never read process.env.VITEST here.\n */\nexport const a = 1\n",
        "/* VITEST is not read */ export const a = 1\n",
        "// process.env.VITEST\nexport const a = 1\n",
        "/*\n * JEST_WORKER_ID\n *\n */\n",
    ],
)
def test_real_comments_still_skipped(source: str) -> None:
    assert codes({"src/a.ts": source}) == set()


# ---------------------------------------------------------------------------
# R6 (leak scan part): an AWS secret access key pasted into any file is found


def test_aws_secret_access_key_is_found_without_its_value() -> None:
    value = "wJalrXUtnFEMI/K7MDENG/bPxRfiCY" + "EXAMPLEKEY"
    for path, text in [
        ("src/settings.py", f"aws_secret_access_key = '{value}'\n"),
        ("notes/creds.ini", f"[default]\nAWS_SECRET_ACCESS_KEY={value}\n"),
        ("deploy/env.json", f'{{"aws_secret_access_key": "{value}"}}\n'),
    ]:
        results = scan({path: text.encode()}, acceptance_paths=("tests/acceptance/**",))
        assert [f.code for f in results] == ["secret"], path
        assert value not in results[0].detail_ko and "aws_secret_access_key" in results[0].detail_ko


def test_aws_secret_name_without_a_key_passes() -> None:
    text = "aws_secret_access_key = os.environ['AWS_SECRET_ACCESS_KEY']\n"
    assert scan({"src/settings.py": text.encode()}, acceptance_paths=("tests/acceptance/**",)) == []
