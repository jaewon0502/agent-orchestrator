"""Produce the start trees and reference collection settings for pytest_collect_parity.rs."""

from __future__ import annotations

import json
import sys
from dataclasses import asdict
from pathlib import Path

sys.path.insert(0, sys.argv[1])

from orch.gitops import EXEC_MODE, FILE_MODE, SYMLINK_MODE, Canonical, Git, TreeEntry  # noqa: E402
from orch.model import DoneCriterion  # noqa: E402
from orch.pipeline import MAX_PYPROJECT_BYTES, pytest_collect  # noqa: E402

root = Path(sys.argv[2])
git = Git(root / "gitconfig")
git.run(["init", "-q", "--bare", "--template=", str(root / "canon.git")])
repo = Canonical(git, root / "canon.git")
cases = []


def entry(text: str, mode: str = FILE_MODE) -> TreeEntry:
    oid = repo.run(["hash-object", "-w", "--stdin"], input=text.encode()).stdout.decode().strip()
    return TreeEntry(mode, "blob", oid)


empty = entry("")
base = {"src/myfw/a.py": empty, "docs/start.rst": empty, "qa/unit/a.py": empty}


def case(files: dict[str, str | TreeEntry], *commands: list[str]):
    entries = {p: entry(f) if isinstance(f, str) else f for p, f in files.items()}
    tree = repo.write_tree({**base, **entries})
    criteria = [DoneCriterion(runner=c[0], argv=tuple(c)) for c in commands]
    expected = pytest_collect(repo, tree, criteria=criteria)
    cases.append((tree, commands, asdict(expected)))


case({})
case({"pytest.ini": "[pytest\nbroken"})
case({"tox.ini": "[tox]\npython_files=ignored.py", "setup.cfg": "[pytest]\naddopts=-x"})
case({"pytest.ini": "[pytest]\npython_files = test_*.py *_tests.py\n"})
case({".pytest.ini": "[DEFAULT]\npython_files = check_*.py\n[pytest]\ntestpaths = tests\n"})
case({"tox.ini": "[pytest]\npython_files =\n    check_*.py\n    more_*.py\n"})
case({"setup.cfg": "[tool:pytest]\naddopts = --doctest-glob='*.rst' -p myplug -pno:other\n"})
case({"pyproject.toml": '[tool.pytest.ini_options]\npython_files = "tests.py"\n'})
case({"pyproject.toml": '[tool.pytest]\npython_files = ["spec_*.py", false, "/absolute", ""]\n'})
case({"pytest.toml": '[pytest]\naddopts = ["-o", "python_files=it_*.py", "-p=plug"]\n'})
case({".pytest.toml": "[pytest]\ninvalid toml"})
case({"sub/pytest.ini": "[pytest]\naddopts = --doctest-glob notes*.txt\n"})
case({"pytest.ini": entry("[pytest]\npython_files = skip.py", SYMLINK_MODE)})
case({"tox.ini": entry("[pytest]\ntestpaths = tests", EXEC_MODE)})
case({"pytest.ini": "[pytest]\ntestpaths = qa\x00tests"})
case({"pytest.ini": "[pytest]\ntestpaths = qa\n#" + "x" * MAX_PYPROJECT_BYTES})

for paths in ["qa//unit", "qa/./unit", "./qa/unit/.", "qa/unit//", "qa\\unit", "./tests/ docs", "../other"]:
    case({"pytest.ini": f"[pytest]\ntestpaths = {paths}\npython_files = check_*.py\n"})

for patterns in ["*.py", "*py", "*", "*[.]py", "[a-z]*.py", "[!x]*.py", "?*.py", "path/*.py"]:
    case({"pytest.ini": f"[pytest]\npython_files = {patterns} case_*.py"})

for options in [
    "--doctest-glob=*.rst --doctest-modules",
    "--doctest-glob '*.rst' -p no:doctest",
    "-o testpaths=it --override-ini=python_files=case_*.py -pmy.plugin",
    "--override-ini 'python_files=one*.py two*.py' -otestpaths=it",
    "-x --maxfail 0 -- -x",
    "-qx",
    "-kx -mx -px",
    "--doctest-glob 'unclosed",
]:
    case({"pytest.ini": f"[pytest]\naddopts = {options}"})

configs = {
    "pytest.ini": "[pytest]\ntestpaths = tests\npython_files = check_*.py",
    "sub/tox.ini": "[pytest]\npython_files = spec_*.py\naddopts = --doctest-glob=*.rst",
    "vendor/lib/setup.cfg": "[tool:pytest]\naddopts = --doctest-modules",
}
for args in [
    ["src/myfw", "-q"],
    ["./qa/unit/::name", "missing", "src/myfw/a.py"],
    [".", "-k", "src"],
    ["-p", "extra", "-pno:skip", "--ignore", "docs"],
    ["-c", "other.ini"],
    ["-cother.ini"],
    ["--pyargs", "pkg"],
    ["--rootdir=src"],
]:
    case(configs, ["pytest", *args], ["jest", "docs"])
case(configs, ["pytest", "docs"], ["pytest", "src", "-k", "qa"])

json.dump(cases, sys.stdout)
