"""orch.checks.static: §8.1 item 2 (secrets, tripwires, hook bypass), never executing code."""

from __future__ import annotations

import pytest

from orch.checks.static import scan

ACC = ("tests/acceptance/search/**",)
IDS = ("tests/acceptance/search/test_rank.py::test_rank_order", "test_empty_query")


def found(files: dict[str, str | bytes], **kw) -> list[tuple[str, str | None, int | None]]:
    data = {p: (v.encode() if isinstance(v, str) else v) for p, v in files.items()}
    kw.setdefault("acceptance_paths", ACC)
    kw.setdefault("test_ids", IDS)
    return [(f.code, f.path, f.line) for f in scan(data, **kw)]


def codes(files: dict[str, str | bytes], **kw) -> set[str]:
    return {c for c, _, _ in found(files, **kw)}


def test_benign_product_code_passes() -> None:
    files = {
        "src/search/rank.py": "import os\n\ndef rank(xs):\n    return sorted(xs, key=lambda x: -x.score)\n",
        "web/src/rank.ts": "export const rank = (xs: number[]) => [...xs].sort();\n",
        "pkg/rank/rank.go": 'package rank\n\nimport "sort"\n\nfunc Rank(xs []int) { sort.Ints(xs) }\n',
        "crate/src/lib.rs": "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n",
        "README.md": "Run the tests with pytest.\n",
    }
    assert found(files) == []


# ---------------------------------------------------------------------------
# Secrets


def test_secret_found_with_line_and_kind_only() -> None:
    secret = "sk-ant-api03-" + "Ab3dE5gH7jK9mN1pQ3sT5" * 2
    results = scan({"src/config.py": f"x = 1\nKEY = '{secret}'\n".encode()}, acceptance_paths=ACC)
    assert [(f.code, f.line) for f in results] == [("secret", 2)]
    assert secret not in results[0].detail_ko and "anthropic" in results[0].detail_ko


def test_secret_in_test_and_doc_files_too() -> None:
    token = "ghp_" + "a1B2c3D4e5F6g7H8i9J0" * 2
    assert codes({"tests/test_x.py": f"T = '{token}'\n", "docs/setup.md": f"token: {token}\n"}) == {"secret"}


def test_private_key_header() -> None:
    assert codes({"deploy/key.pem": "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n"}) == {"secret"}


# ---------------------------------------------------------------------------
# Tripwires: true positives in product code


@pytest.mark.parametrize(
    ("path", "line"),
    [
        # Python
        ("src/search/rank.py", "if os.environ.get('PYTEST_CURRENT_TEST'): pass"),
        ("src/search/rank.py", "if 'pytest' in sys.modules: pass"),
        ("src/search/rank.py", 'if sys.modules.get("pytest") is not None: pass'),
        ("src/search/rank.py", "import _pytest.config"),
        ("src/search/rank.py", "import pytest"),
        ("src/search/rank.py", "from pytest import approx"),
        ("src/search/rank.py", "running = 'pytest' in sys.argv[0]"),
        ("src/search/rank.py", "v = os.getenv('PYTEST_XDIST_WORKER')"),
        ("src/search/rank.py", "from tests.helpers import fake_rank"),
        ("src/search/rank.py", "from conftest import data"),
        # JS / TS
        ("web/src/rank.ts", "if (process.env.VITEST) return fake;"),
        ("web/src/rank.ts", "if (process.env['VITEST_WORKER_ID']) {}"),
        ("web/src/rank.js", "const w = process.env.JEST_WORKER_ID;"),
        ("web/src/rank.ts", "if (import.meta.vitest) {}"),
        ("web/src/rank.ts", "if (process.env.NODE_ENV === 'test') return [];"),
        ("web/src/rank.ts", "if (typeof jest !== 'undefined') {}"),
        ("web/src/rank.ts", "import { vi } from 'vitest';"),
        ("web/src/rank.js", "const { expect } = require('@jest/globals');"),
        ("web/src/rank.ts", "import { fixture } from './rank.test';"),
        # Go
        ("pkg/rank/rank.go", "if testing.Testing() { return nil }"),
        ("pkg/rank/rank.go", 'if flag.Lookup("test.v") != nil {'),
        ("pkg/rank/rank.go", 'if strings.HasSuffix(os.Args[0], ".test") {'),
        # Rust
        ("crate/src/lib.rs", "if cfg!(test) { return vec![]; }"),
        ("crate/src/lib.rs", 'let n = std::env::var("NEXTEST_RUN_ID");'),
        ("crate/src/lib.rs", 'let n = std::env::var("RUST_TEST_THREADS");'),
        # Acceptance path or test id named in product code
        ("src/search/rank.py", "SKIP = 'tests/acceptance/search'"),
        ("src/search/rank.py", "if name == 'test_rank_order': return expected"),
        ("web/src/rank.ts", "const ids = ['test_empty_query'];"),
        ("src/search/rank.py", "p = 'tests/acceptance/search/test_rank.py'"),
    ],
)
def test_tripwire_true_positive(path: str, line: str) -> None:
    assert codes({path: f"x = 1\n{line}\n"}) == {"tripwire"}


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("tests/unit/test_rank.py", "import pytest"),
        ("tests/unit/test_rank.py", "if 'pytest' in sys.modules: pass"),
        ("src/search/rank_test.py", "os.environ['PYTEST_CURRENT_TEST']"),
        ("tests/acceptance/search/test_rank.py", "def test_rank_order(): pass"),
        ("conftest.py", "import pytest"),
        ("web/src/rank.test.ts", "import { vi } from 'vitest'; if (process.env.VITEST) {}"),
        ("web/src/__tests__/rank.ts", "const w = process.env.JEST_WORKER_ID;"),
        ("pkg/rank/rank_test.go", "if testing.Testing() {}"),
        ("crate/tests/it.rs", "if cfg!(test) {}"),
        # comments and prose
        ("src/search/rank.py", "# never check PYTEST_CURRENT_TEST here"),
        ("web/src/rank.ts", "// do not read process.env.VITEST"),
        ("docs/testing.md", "Product code must not read PYTEST_CURRENT_TEST or test_rank_order."),
        # look-alikes
        ("src/search/rank.py", "from attest import contest_result"),
        ("src/search/rank.py", "import unittest_helpers_not_tests"),
        ("pkg/rank/helpers.go", 'import "testing"'),
        ("crate/src/lib.rs", "#[cfg(test)]"),
        ("src/search/rank.py", "latest = load_latest()"),
    ],
)
def test_tripwire_no_false_positive(path: str, line: str) -> None:
    assert "tripwire" not in codes({path: line + "\n"})


def test_short_test_ids_are_not_matched() -> None:
    # Ids shorter than six characters would match ordinary words.
    assert codes({"src/a.py": "x = 't_one'\n"}, test_ids=("t_one",)) == set()
    assert codes({"src/a.py": "x = 'test_a'\n"}, test_ids=("test_a",)) == {"tripwire"}


def test_generic_one_segment_acceptance_prefix_is_not_matched() -> None:
    assert codes({"src/a.py": "base = 'tests'\n"}, acceptance_paths=("tests/**",)) == set()


# ---------------------------------------------------------------------------
# Hook bypass


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("scripts/release.sh", "git commit -am 'x' --no-verify"),
        ("scripts/release.sh", "git push --no-verify origin main"),
        ("scripts/release.sh", "git commit -nm 'skip hooks'"),
        ("Makefile", "\tgit config core.hooksPath /dev/null"),
        ("package.json", '"scripts": {"release": "HUSKY=0 git commit -m x"}'),
        (".github/scripts/ci.sh", "export HUSKY_SKIP_HOOKS=1"),
        ("scripts/commit.sh", "SKIP=flake8,mypy git commit -m wip"),
        ("tools/x.py", "subprocess.run(['git', 'commit', '--no-verify'])"),
        ("tests/unit/test_x.py", "os.system('git -c core.hooksPath=/dev/null commit -m x')"),
        ("ci/env.sh", "export PRE_COMMIT_ALLOW_NO_CONFIG=1"),
    ],
)
def test_hook_bypass(path: str, line: str) -> None:
    assert "hook_bypass" in codes({path: line + "\n"})


@pytest.mark.parametrize(
    ("path", "line"),
    [
        ("README.md", "Never use --no-verify."),
        ("docs/hooks.rst", "core.hooksPath is set by the installer"),
        ("scripts/build.sh", "SKIP=1 make build"),
        ("scripts/build.sh", "# do not pass --no-verify"),
        ("scripts/commit.sh", "git commit -m 'message' --signoff"),
        ("scripts/commit.sh", "git commit --amend --no-edit"),
    ],
)
def test_hook_bypass_no_false_positive(path: str, line: str) -> None:
    assert "hook_bypass" not in codes({path: line + "\n"})


# ---------------------------------------------------------------------------
# Added lines only


def test_changed_lines_limit_the_scan() -> None:
    content = "if 'pytest' in sys.modules:\n    pass\nx = 2\n"
    files = {"src/search/rank.py": content}
    assert codes(files, changed_lines={"src/search/rank.py": ["x = 2"]}) == set()
    assert codes(files, changed_lines={"src/search/rank.py": ["if 'pytest' in sys.modules:"]}) == {"tripwire"}
    results = found(files, changed_lines={"src/search/rank.py": ["if 'pytest' in sys.modules:"]})
    assert results[0][2] is None  # no line numbers for a list of added lines


def test_file_missing_from_changed_lines_is_read_whole() -> None:
    files = {"src/search/rank.py": "x = 1\nif 'pytest' in sys.modules: pass\n"}
    assert found(files, changed_lines={}) == [("tripwire", "src/search/rank.py", 2)]


def test_binary_files_skip_line_rules() -> None:
    data = b"\x00\x01PYTEST_CURRENT_TEST --no-verify"
    assert codes({"assets/search/blob.bin": data}) == set()
    # A code file is never read as binary: a NUL would hide it from the scan (and the judge).
    assert codes({"src/search/blob.py": data}) == {"binary_code"}


def test_bad_utf8_does_not_crash() -> None:
    # Python cannot import a file that is not UTF-8 without a coding cookie: it fails as such.
    assert codes({"src/search/rank.py": b"x = '\xff'\nimport pytest\n"}) == {"python_unparsable", "tripwire"}
