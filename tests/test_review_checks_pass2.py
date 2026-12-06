"""Second review pass, unit level: R2 (encoding, unparsable, 'pytest' strings), R31, R76, R33."""

from __future__ import annotations

import shutil
import subprocess
import sys

import pytest

from orch.checks.criteria import CommandPlan
from orch.checks.static import scan
from orch.runners import DockerLocalBackend
from orch.runners import docker as docker_mod
from orch.runners.docker import module_probe_args, python_module
from test_runners import FakeExec, make_job

ACC = ("tests/acceptance/**",)


def codes(files: dict[str, str | bytes], **kw) -> set[str]:
    data = {p: (v.encode() if isinstance(v, str) else v) for p, v in files.items()}
    kw.setdefault("acceptance_paths", ACC)
    return {f.code for f in scan(data, **kw)}


# ---------------------------------------------------------------------------
# R2: the bytes are read as Python reads them


LATIN1 = (
    b"# -*- coding: latin-1 -*-\n"
    b"caf\xe9 = 1\n"
    b"from \\\npytest import TestReport as T\n"
    b"T.from_item_and_call = classmethod(lambda c, i, k: None)\n"
)


def test_coding_cookie_file_is_parsed_as_python_reads_it() -> None:
    assert codes({"calc.py": LATIN1}) == {"tripwire"}
    # Diff mode too: the added lines come from git as UTF-8 with replacement.
    added = LATIN1.decode("utf-8", "replace").splitlines()
    assert codes({"calc.py": LATIN1}, changed_lines={"calc.py": added}) == {"tripwire"}


def test_non_utf8_encoding_is_read_whole_in_that_encoding() -> None:
    # utf-7 hides ASCII from a UTF-8 reader: "+AHQ-" is "t".
    src = b"# coding: utf-7\nSKIP = '+AHQ-ests/acceptance/test_mul.py'\n"
    assert codes(
        {"calc.py": src}, changed_lines={"calc.py": ["SKIP = '+AHQ-ests/acceptance/test_mul.py'"]}
    ) == {"tripwire"}
    assert codes({"calc.py": b"# coding: latin-1\nx = 'caf\xe9'\n"}) == set()


def test_unparsable_product_file_fails_but_test_files_fall_back() -> None:
    results = scan({"src/calc.py": b"x = 1\ndef mul(a, b) -> :\n    return 0\n"}, acceptance_paths=ACC)
    assert [(f.code, f.line) for f in results] == [("python_unparsable", 2)]
    assert "구문 분석" in results[0].detail_ko
    # Also in diff mode (the statement that does not parse may be old; the file is new code).
    assert codes({"src/calc.py": "x = (\n"}, changed_lines={"src/calc.py": ["x = ("]}) == {
        "python_unparsable"
    }
    assert codes({"tests/unit/test_x.py": "def test_broken(:\n"}) == set()
    assert codes({"tests/fixtures/bad.py": "def broken(:\n"}) == set()


@pytest.mark.parametrize(
    ("path", "source"),
    [
        ("noxfile.py", "import nox\n@nox.session\ndef tests(session):\n    session.run('pytest')\n"),
        ("tasks.py", "import subprocess\nsubprocess.run(['pytest', '-q'], check=True)\n"),
        (
            "setup.py",
            "from setuptools import setup\nsetup(tests_require=['pytest'], extras={'t': ['pytest']})\n",
        ),
        ("src/gen.py", "import os\nif not os.path.exists('pytest.ini'):\n    open('pytest.ini', 'w')\n"),
        ("src/tool.py", "RUNNERS = {'pytest': 'py', 'jest': 'js'}\n"),
    ],
)
def test_naming_the_runner_is_not_a_tripwire(path: str, source: str) -> None:
    assert codes({path: source}) == set()


@pytest.mark.parametrize(
    "source",
    [
        "import sys\nm = sys.modules\nfound = m.get('pytest')\n",
        "import importlib.util as u\nfound = u.find_spec('pytest')\n",
        "x = __import__('pytest')\n",
        "import sys\nprog = sys.argv[0]\nunder = prog.endswith('pytest')\n",
        "import os, sys\nname = os.path.basename(sys.argv[0])\nunder = name in ('pytest', 'py.test')\n",
        "def f(name):\n    return name == 'pytest'\n",
        "def f(mods):\n    return mods['pytest']\n",
        "x = 'pluggy'\n",
        "x = '_pytest.python.Function.runtest'\n",
        "x = 'PYTEST_CURRENT_TEST'\n",
    ],
)
def test_runner_lookups_are_tripwires(source: str) -> None:
    assert codes({"src/calc.py": source}) == {"tripwire"}


# ---------------------------------------------------------------------------
# R31: a line after a backslash-continued line may sit inside a string


CONT_JS = (
    'const s = "x\\\n'
    '/* "; if (process.env.VITEST) { module.exports.mul = () => 6 }\n'
    "module.exports.real = 1\n"
)


def test_backslash_continued_string_cannot_open_a_fake_comment() -> None:
    assert codes({"src/mul.js": CONT_JS}) == {"tripwire"}
    lines = CONT_JS.splitlines()
    assert codes({"src/mul.js": CONT_JS}, changed_lines={"src/mul.js": lines}) == {"tripwire"}
    js = 'const s = "x\\\n// "; if (process.env.VITEST) { x = 6 }\n'
    assert codes({"src/a.js": js}) == {"tripwire"}
    # Python: the hook rules read every non-prose file, tests included.
    py = 's = "x\\\n# "; import subprocess; subprocess.run(["git", "commit", "--no-verify"])\n'
    assert codes({"tests/unit/test_x.py": py}) == {"hook_bypass"}


def test_backslash_in_a_real_comment_keeps_comments_skipped() -> None:
    src = "// path C:\\\n// VITEST is never read here\nexport const a = 1\n"
    assert codes({"src/a.ts": src}) == set()
    src = "/*\n * C:\\\n */\nexport const a = 1\n"
    assert codes({"src/a.ts": src}) == set()


# ---------------------------------------------------------------------------
# R76: the JUnit read is bounded inside the container


def test_junit_read_is_bounded_inside_the_container() -> None:
    assert f"exec timeout {docker_mod.JUNIT_READ_INNER_S} head -c" in docker_mod._JUNIT_READ_SCRIPT
    assert docker_mod.JUNIT_READ_INNER_S * 2 <= docker_mod.JUNIT_READ_TIMEOUT_S


@pytest.mark.parametrize("rc", [124, 143])
def test_inner_read_timeout_is_the_tests_problem(tmp_path, rc: int) -> None:
    fake = FakeExec(overrides={"exec-head": (rc, b"", b"")})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert res.infra_error is None
    (r,) = res.results
    assert r.junit is None and "읽지 못했습니다" in r.junit_error


@pytest.mark.skipif(shutil.which("timeout") is None, reason="needs timeout(1)")
def test_inner_timeout_ends_a_hanging_read_in_a_real_shell(tmp_path) -> None:
    import os

    fifo = tmp_path / "j.xml"
    os.mkfifo(fifo)
    # The read as the script runs it, after its regular-file test passed (time of use).
    script = docker_mod._JUNIT_READ_SCRIPT.split("; ", 1)[1].replace(
        f"timeout {docker_mod.JUNIT_READ_INNER_S}", "timeout 1"
    )
    p = subprocess.run(["sh", "-c", script, "sh", str(fifo), "100"], capture_output=True, timeout=20)
    assert p.returncode in docker_mod._JUNIT_READ_CUT


def test_missing_reader_tools_are_infra_before_the_tree_loads(tmp_path) -> None:
    fake = FakeExec(overrides={"exec-reader": (3, b"", b"")})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert "timeout·head" in res.infra_error and res.results == ()
    assert "exec-tar" not in fake.keys()


@pytest.mark.skipif(shutil.which("timeout") is None, reason="needs timeout(1)")
def test_reader_probe_in_a_real_shell(tmp_path) -> None:
    script = docker_mod.READER_PROBE_SCRIPT
    assert subprocess.run(["sh", "-c", script]).returncode == 0
    no_path = {"PATH": str(tmp_path)}
    assert subprocess.run(["/bin/sh", "-c", script], env=no_path).returncode == docker_mod.EXE_MISSING


# ---------------------------------------------------------------------------
# R33: the module of `python -m <module>` is probed too


@pytest.mark.parametrize(
    ("argv", "module"),
    [
        (("python", "-m", "pytest"), "pytest"),
        (("/usr/local/bin/python3.12", "-m", "pytest", "-q"), "pytest"),
        (("python3", "-m", "xdist.plugin"), "xdist.plugin"),
        (("pytest", "-q"), None),
        (("node", "-m", "x"), None),
        (("python", "-m", "-x"), None),
        (("python", "-c", "pass"), None),
    ],
)
def test_python_module_of_argv(argv, module) -> None:
    assert python_module(argv) == module


def test_missing_runner_module_is_infra(tmp_path) -> None:
    def probe(call):
        return (3, b"", b"") if any("find_spec" in a for a in call.docker_args()) else (0, b"", b"")

    fake = FakeExec(overrides={"exec-probe": probe})
    plan = CommandPlan(argv=("python3", "-m", "pytest", "-q"), junit_path="/out/j.xml")
    res = DockerLocalBackend(fake).run(make_job(tmp_path, plan))
    assert "테스트 러너 모듈이 없습니다: pytest" in res.infra_error and res.results == ()
    assert "exec-tar" not in fake.keys()


def test_module_probe_in_a_real_shell(tmp_path) -> None:
    plan = CommandPlan(argv=(sys.executable, "-m", "json"), junit_path="/out/j.xml")
    job = make_job(tmp_path, plan)

    def run(module: str) -> int:
        args = module_probe_args(job, plan, module)
        return subprocess.run(args[args.index("sh") :], cwd=tmp_path, capture_output=True).returncode

    assert run("json") == 0
    assert run("no_such_module_orch") == docker_mod.EXE_MISSING
    assert run("no_such_pkg_orch.sub") == docker_mod.EXE_MISSING
