"""E2E harness for the DESIGN §14 P1a acceptance suite (tests/e2e). No tests here.

``E2EWorld`` extends the W3-A ``World`` (tests/test_manager_fakes.py):

- ``bin/claude`` and ``bin/agy`` run ``fake_worker.py``: stream-json built from the P0
  samples with the launch's values patched in, for R1 workers AND R0 judges. The
  manager runs with ``judge_run=None``, so ``judge.run_judge`` -> ``proc.run`` -> a
  real fake-CLI process, with the post-checks (snapshot, R0 tool allowlist, reads in
  the snapshot) and the diversity recompute on the served model.
- ``source_env`` is full of other credentials (``POISON_ENV``): every e2e worker
  proves the §6.3 env allowlist; the fake CLI dumps its environment.
- ``r2_factory`` records which host asked for an R2 backend.

Also here: the five-card example goal, a main-ref recorder that re-runs the
acceptance tests of every ``main`` the manager wrote, and the live human-socket
pieces for driving the `orch` CLI (identity code writer, permissive peer check).

No real CLI, keychain, launchctl, docker or network is used.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

from orch.gitops import Canonical
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict
from test_manager_fakes import RED_TEST, World, crit

HERE = Path(__file__).resolve().parent
TESTS = HERE.parent
SRC = TESTS.parent / "src"
FAKE_WORKER = HERE / "fake_worker.py"

LAUNCHER = """#!{python} -IS
import os, sys
os.execv(sys.executable, [sys.executable, "-I", "-S", {worker!r}, {harness!r}, {state!r}, *sys.argv[1:]])
"""

#: Credentials and agent plumbing a person's shell may hold. None of it may reach a worker
#: (§6.3: one credential per worker, the env allowlist). Values are made up.
POISON_ENV = {
    "ANTHROPIC_API_KEY": "poison-anthropic-api-key-0001",
    "ANTHROPIC_AUTH_TOKEN": "poison-anthropic-auth-0002",
    "ANTHROPIC_BASE_URL": "http://poison.invalid",
    "OPENAI_API_KEY": "poison-openai-0003",
    "GEMINI_API_KEY": "poison-gemini-0004",
    "GOOGLE_API_KEY": "poison-google-0005",
    "GOOGLE_APPLICATION_CREDENTIALS": "/poison/adc.json",
    "GH_TOKEN": "poison-gh-0006",
    "GITHUB_TOKEN": "poison-github-0007",
    "AWS_ACCESS_KEY_ID": "POISONAWSKEYID000008",
    "AWS_SECRET_ACCESS_KEY": "poison-aws-secret-0009",
    "SSH_AUTH_SOCK": "/poison/agent.sock",
    "SSH_AGENT_PID": "4242",
    "CLAUDE_CODE_OAUTH_TOKEN": "poison-other-oauth-0010",
    "CLAUDE_CODE_USE_BEDROCK": "1",
    "NPM_TOKEN": "poison-npm-0011",
    "PYTHONPATH": "/poison/pythonpath",
    "GIT_ASKPASS": "/poison/askpass",
    "HOME": "/poison/home",
}


def source_env() -> dict[str, str]:
    """The manager's environment as a person's login shell would leave it."""
    return {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LANG": "en_US.UTF-8", **POISON_ENV}


class E2EWorld(World):
    """A World whose CLIs are ``fake_worker.py`` and whose judges run for real."""

    def __init__(self, root: Path, *, create: bool = True, clock: Any = None) -> None:
        super().__init__(root, create=False, clock=clock)
        self.fake_dir = root / "fake"
        self.counts = self.fake_dir / "counts"
        self.r2_hosts: list[str] = []
        if create:
            self._create()

    def _create(self) -> None:
        for sub in ("env", "counts", "streams"):
            (self.fake_dir / sub).mkdir(parents=True, exist_ok=True)
        super()._create()  # control files, source repo, W3-A launchers (replaced below)
        self.judge_plan({})
        self.behave({})
        for harness in ("claude", "agy"):
            exe = self.bin / harness
            exe.write_text(
                LAUNCHER.format(
                    python=sys.executable, worker=str(FAKE_WORKER), harness=harness, state=str(self.fake_dir)
                ),
                encoding="utf-8",
            )
            os.chmod(exe, 0o700)

    def behave(self, plan: Any) -> None:
        if hasattr(self, "fake_dir"):
            (self.fake_dir / "behave.json").write_text(json.dumps(plan), encoding="utf-8")

    def judge_plan(self, plan: dict[str, list[Any]]) -> None:
        (self.fake_dir / "judge.json").write_text(json.dumps(plan, ensure_ascii=False), encoding="utf-8")

    def manager(self, **kw: Any) -> Any:
        kw.setdefault("judge_run", None)
        kw.setdefault("source_env", source_env())
        kw.setdefault("r2_factory", self._r2_for)
        return super().manager(**kw)

    def _r2_for(self, host: Any) -> Any:
        self.r2_hosts.append(host.id)
        return self.r2

    # ------------------------------------------------------------------ fake CLI records

    def _lines(self, name: str) -> list[dict[str, Any]]:
        path = self.fake_dir / name
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]

    def procs(self) -> list[dict[str, Any]]:
        """Every fake CLI start: pid, pgid, harness, role (worker/judge), card, attempt, child."""
        return self._lines("procs.jsonl")

    def judges(self) -> list[dict[str, Any]]:
        """Every fake judge run: harness, model, cwd, title, verdict, tool, read."""
        return self._lines("judges.jsonl")

    def envs(self) -> dict[str, dict[str, str]]:
        """The environment each fake CLI process started with, by ``<harness>-<pid>``."""
        return {
            p.stem: json.loads(p.read_text(encoding="utf-8")) for p in (self.fake_dir / "env").glob("*.json")
        }

    def jobs_for(self, attempt_id: str) -> list[str]:
        """R2 jobs of one attempt's checks (job ids ``<attempt>-red|-acc|-fb*|-fc*``)."""
        return [j.job_id for j in self.r2.jobs if j.job_id.startswith(attempt_id + "-")]


# --------------------------------------------------------------------------- main ref


class MainRecorder:
    """Records every value the manager writes to ``refs/heads/main`` (install with monkeypatch)."""

    def __init__(self) -> None:
        self.shas: list[str] = []
        self._real = Canonical.update_ref_cas

    def install(self, monkeypatch: Any) -> MainRecorder:
        real = self._real

        def recording(canonical: Canonical, ref: str, new: str, expected_old: str | None) -> bool:
            ok = real(canonical, ref, new, expected_old)
            if ok and ref == "refs/heads/main":
                self.shas.append(new)
            return ok

        monkeypatch.setattr(Canonical, "update_ref_cas", recording)
        return self


def tree_files(canonical: Any, sha: str) -> dict[str, str]:
    tree = canonical.tree_of(sha)
    return {p: canonical.blob_text(e.oid).text for p, e in canonical.ls_tree(tree).items()}


def run_acceptance_on(
    canonical: Any, sha: str, dirs: tuple[str, ...]
) -> subprocess.CompletedProcess[str] | None:
    """Check out ``sha`` into a temp dir and run real pytest on the acceptance ``dirs`` it has.

    None when the commit has none of them (nothing to be red)."""
    files = tree_files(canonical, sha)
    present = [d for d in dirs if any(p.startswith(d + "/") for p in files)]
    if not present:
        return None
    tmp = Path(tempfile.mkdtemp(prefix="orch-e2e-main-"))
    try:
        for rel, text in files.items():
            p = tmp / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")
        env = {"PATH": os.environ.get("PATH", os.defpath), "PYTHONDONTWRITEBYTECODE": "1", "HOME": str(tmp)}
        if os.environ.get("PYTHONPATH"):  # a pytest that is importable only that way (CI, VM)
            env["PYTHONPATH"] = os.environ["PYTHONPATH"]
        return subprocess.run(
            [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", *present],
            cwd=tmp,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


# --------------------------------------------------------------------------- the example goal

CONFTEST = (
    'import pytest\n\n\n@pytest.fixture\ndef pair():\n    """Two small numbers for calc tests."""\n'
    "    return (2, 3)\n"
)
USAGE_MD = "# calc\n\n`add(a, b)` and `mul(a, b)`.\n"
CALC_WITH_MUL = "def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n"
FLOW_TEST = (
    "from pathlib import Path\n\n\n"
    "def test_flow():\n"
    "    from calc import add, mul\n\n"
    "    assert mul(add(1, 1), 3) == 6\n"
    "    assert Path('docs/usage.md').read_text().startswith('# calc')\n"
    "    assert 'def pair' in Path('tests/conftest.py').read_text()\n"
)
TITLES = {
    "T1": "mul 수락 테스트",
    "B1": "mul 구현",
    "D1": "사용법 문서",
    "P1": "테스트 공용 fixture",
    "E2E": "종단 수락",
}


def five_cards() -> list[dict[str, Any]]:
    """A test card, its build card, a chore, a plan card on a protected file, the e2e card."""
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": TITLES["T1"],
            "instructions": "tests/acceptance/test_mul.py에 mul 테스트를 쓴다",
            "owns_paths": ["tests/acceptance/**"],
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": TITLES["B1"],
            "instructions": "calc.py에 mul을 더한다",
            "owns_paths": ["calc.py"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/**"],
                "test_ids": ["test_mul", "test_mul_zero"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "D1",
            "kind": "chore",
            "title": TITLES["D1"],
            "instructions": "docs/usage.md에 사용법을 쓴다",
            "owns_paths": ["docs/**"],
        },
        {
            "slug": "P1",
            "kind": "plan",
            "title": TITLES["P1"],
            "instructions": "tests/conftest.py에 pair fixture를 둔다",
            "owns_paths": ["tests/conftest.py"],
            "size_planned": "small",
        },
        {
            "slug": "E2E",
            "kind": "test",
            "end_to_end": True,
            "title": TITLES["E2E"],
            "instructions": "tests/e2e/test_flow.py를 쓴다",
            "owns_paths": ["tests/e2e/**"],
            "acceptance": {"paths": ["tests/e2e/**"], "test_ids": ["test_flow"]},
            "done_criteria": [crit("pytest", "tests/e2e", "-q", tests_min=1)],
        },
    ]


def five_behaviours(first: int = 1) -> dict[str, Any]:
    """Worker behaviour per card id (cards get ids C<first>.. in file order)."""
    files = [
        {"tests/acceptance/test_mul.py": RED_TEST},
        {"calc.py": CALC_WITH_MUL},
        {"docs/usage.md": USAGE_MD},
        {"tests/conftest.py": CONFTEST},
        {"tests/e2e/test_flow.py": FLOW_TEST},
    ]
    return {f"C{first + i:05d}": [{"do": "done", "files": f}] for i, f in enumerate(files)}


# --------------------------------------------------------------------------- live human socket

CODE_RE = re.compile(r"확인 코드: ([A-Z0-9]{6})")
#: The terminal the fake tty_of_pid reports; the code writer never opens it.
FAKE_TTY = "/dev/ttys901"


class CodeWriter:
    """IdentityGate writer: keeps every code line instead of writing to a terminal."""

    def __init__(self) -> None:
        self.writes: list[tuple[str, str]] = []
        self._lock = threading.Lock()

    def __call__(self, tty_path: str, text: str) -> None:
        with self._lock:
            self.writes.append((tty_path, text))

    def code(self) -> str:
        """The last code shown, as the person reads it off their terminal."""
        with self._lock:
            m = CODE_RE.search(self.writes[-1][1]) if self.writes else None
        assert m, f"no identity code was shown: {self.writes!r}"
        return m.group(1)


def permissive_peer(conn: Any) -> tuple[PeerIdentity, PeerVerdict]:
    """P1a-DEFAULT (tests): the in-process CLI shares the manager's pid and runs under an
    agent CLI, so the real peer check would refuse it; the identity code is what is tested."""
    return PeerIdentity(pid=4242, uid=os.getuid()), PeerVerdict(PeerLevel.OPERATE, ())


@contextmanager
def short_root(prefix: str = "oe") -> Iterator[Path]:
    """A short /tmp root: a macOS socket path is at most 104 bytes."""
    d = Path(tempfile.mkdtemp(dir="/tmp", prefix=prefix))
    try:
        yield d
    finally:
        shutil.rmtree(d, ignore_errors=True)


class Bg:
    """Runs ``fn`` on a thread (the CLI side) while the test thread ticks the manager."""

    def __init__(self, fn: Callable[[], Any]) -> None:
        self.value: Any = None
        self.error: BaseException | None = None
        self._t = threading.Thread(target=self._run, args=(fn,), daemon=True)
        self._t.start()

    def _run(self, fn: Callable[[], Any]) -> None:
        try:
            self.value = fn()
        except BaseException as e:  # re-raised on the test thread by result()
            self.error = e

    def done(self) -> bool:
        return not self._t.is_alive()

    def result(self) -> Any:
        self._t.join(30)
        if self.error is not None:
            raise self.error
        return self.value


def orch_cli_env(world: World) -> dict[str, str]:
    """Environment for a real `orch` process pointed at this world."""
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LANG": "en_US.UTF-8",
        "PYTHONPATH": str(SRC),
        "ORCH_CONFIG_HOME": str(world.paths.config_root),
        "ORCH_STATE_HOME": str(world.paths.state_root),
        "HOME": str(world.root),
    }


#: Run in the `orch` child before main: its own-terminal checks (owner decision 2) see a
#: terminal the person opened, not the test runner's ancestry (which may hold an agent CLI).
_NO_AGENT_ABOVE = (
    "from orch import peercheck; "
    "peercheck.process_table = lambda *a, **k: {}; "
    "peercheck.agent_cli_above = lambda pid, table: None; "
)


def orch_process(world: World, *args: str) -> subprocess.Popen[str]:
    """`orch <args>` as its own process (no terminal), like a person typing it."""
    code = _NO_AGENT_ABOVE + "import sys; from orch.cli import main; sys.exit(main(sys.argv[1:]))"
    return subprocess.Popen(
        [sys.executable, "-c", code, *args],
        env=orch_cli_env(world),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )


def group_gone(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False
    return False


def pid_gone(pid: int) -> bool:
    """Not running (a zombie that only waits for its reaper counts as gone)."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False
    out = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True)
    return out.stdout.strip().startswith("Z") or not out.stdout.strip()


def wait_until(pred: Callable[[], bool], timeout: float, step: float = 0.05) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(step)
    return pred()
