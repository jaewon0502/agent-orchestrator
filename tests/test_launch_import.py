"""The launchd jobs and the detached manager can import orch (first-run blocker).

launchd passes no PYTHONPATH, so an orch run from a source checkout through PYTHONPATH
used to register a manager and a watchdog that died with ModuleNotFoundError while the
setup guide said it was coming up. Covered here: the PYTHONPATH decision
(``launchd.child_pythonpath``), the env and plists that carry it, the import check before
anything is written or started, the log's first error line, the setup guide waiting for
the manager to answer, and a real interpreter run with no PYTHONPATH injected by the test.
The import check also proves the job gets this CLI's orch, not another copy: when the
guess is wrong it runs once more with this orch's folder on PYTHONPATH (review 2026-12-08).
"""

from __future__ import annotations

import os
import plistlib
import subprocess
import sys
from pathlib import Path

import pytest

import orch
from cli_fakes import ORCH_IMPORTED, FakeIO, Line, import_check_stdout, short_paths
from orch import launchd
from orch.cli.setup import MANAGER_FIRST_START_WAIT_S, STEPS, SetupGuide, load_state, save_state
from orch.control.init import init as control_init
from orch.launchd import LAUNCHCTL, LaunchdError
from test_cli_setup import Rig

PY = "/opt/venv/bin/python"
#: The folder that holds this orch: what the jobs' PYTHONPATH is when they need one.
SRC = str(Path(orch.__path__[0]).resolve().parent)
ENV = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home", "LANG": "ko_KR.UTF-8"}
IMPORT_CHECK = [PY, "-c", launchd.IMPORT_CHECK_CODE]
#: An older orch the job's own search path would find first (another user site, an install).
OTHER_ORCH = b"/old/site-packages/orch\n"
NO_ORCH = (
    "Traceback (most recent call last):\n"
    '  File "<string>", line 1, in <module>\n'
    "ModuleNotFoundError: No module named 'orch'\n"
)


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


@pytest.fixture
def from_source(monkeypatch):
    """orch imported from a source checkout that sys.executable does not see by itself."""
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: SRC)


@pytest.fixture
def guessed_installed(monkeypatch):
    """The in-process guess says sys.executable finds this orch by itself."""
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: None)


def answers(without: bytes | subprocess.CompletedProcess, with_src: bytes = ORCH_IMPORTED):
    """An import check that answers ``without`` when the env has no PYTHONPATH (stdout,
    or a whole result) and prints ``with_src`` when it carries this orch's folder."""

    def check(argv, env):
        if env.get("PYTHONPATH") == SRC:
            return subprocess.CompletedProcess(argv, 0, with_src, b"")
        if isinstance(without, subprocess.CompletedProcess):
            return without
        return subprocess.CompletedProcess(argv, 0, without, b"")

    return check


class Runner:
    """Fake ``run``: launchctl answers 0; the import check answers ``check`` (a result, an
    exception, or a function of argv and env), by default as a python with this orch."""

    def __init__(self, check=None) -> None:
        self.calls: list[tuple[list[str], dict]] = []
        self.check = check

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        if argv[0] != LAUNCHCTL and self.check is not None:
            if isinstance(self.check, BaseException):
                raise self.check
            if callable(self.check):
                return self.check(list(argv), kw["env"])
            return self.check
        return subprocess.CompletedProcess(argv, 0, import_check_stdout(argv), b"")

    def checks(self) -> list[dict]:
        """The env of each import check, in order."""
        return [kw["env"] for a, kw in self.calls if a[0] != LAUNCHCTL]

    def argvs(self) -> list[list[str]]:
        return [a for a, _ in self.calls]


def _pkg(root: Path) -> Path:
    """``root/orch/__init__.py``; returns the package directory."""
    pkg = root / "orch"
    pkg.mkdir(parents=True)
    (pkg / "__init__.py").write_text("")
    return pkg


# --------------------------------------------------------------------------- the decision


def test_source_checkout_outside_the_search_path_is_carried(tmp_path):
    """The CLI imported orch from a checkout through PYTHONPATH (or `cd src`); the
    python's own search path (stdlib, site-packages) has none."""
    src = tmp_path / "checkout" / "src"
    pkg = _pkg(src)
    site = tmp_path / "site-packages"
    site.mkdir()
    assert launchd.child_pythonpath(pkg, [str(tmp_path / "lib"), str(site)]) == str(src.resolve())


def test_installed_orch_needs_no_pythonpath(tmp_path):
    site = tmp_path / "site-packages"
    pkg = _pkg(site)
    assert launchd.child_pythonpath(pkg, [str(tmp_path / "lib"), str(site)]) is None
    # the same directory through a symlink is the same orch
    link = tmp_path / "site-link"
    link.symlink_to(site)
    assert launchd.child_pythonpath(pkg, [str(link)]) is None


def test_another_orch_copy_on_the_search_path_does_not_count(tmp_path):
    """The CLI runs a checkout through PYTHONPATH; the venv has another copy (an older
    install, or a .pth to another checkout): the job must run the CLI's code."""
    src = tmp_path / "checkout" / "src"
    pkg = _pkg(src)
    site = tmp_path / "site-packages"
    _pkg(site)
    assert launchd.child_pythonpath(pkg, [str(site), str(src)]) == str(src.resolve())  # first one wins
    assert launchd.child_pythonpath(pkg, [str(src), str(site)]) is None


def test_unknown_location_adds_nothing():
    assert launchd.child_pythonpath(None, ["/x"]) is None


def test_pth_dirs_reads_path_lines_like_site(tmp_path):
    site = tmp_path / "site-packages"
    site.mkdir()
    src = tmp_path / "checkout" / "src"
    src.mkdir(parents=True)
    (site / "b-orch-src.pth").write_text(f"# a comment\n\n{src}\nimport os; os.environ\n/does/not/exist\n")
    (site / "a-rel.pth").write_text("rel\n")
    (site / "rel").mkdir()
    (site / ".hidden.pth").write_text(f"{tmp_path}\n")
    assert launchd.pth_dirs(str(site)) == [str(site / "rel"), str(src)]
    assert launchd.pth_dirs(str(tmp_path / "missing")) == []
    # a checkout reached through such a .pth is found without PYTHONPATH
    pkg = _pkg(src)
    assert launchd.child_pythonpath(pkg, [str(site), *launchd.pth_dirs(str(site))]) is None


def test_site_search_path_is_this_pythons_own():
    """Built from the interpreter's configuration: never the test runner's sys.path edits."""
    import sysconfig

    got = launchd.site_search_path()
    assert sysconfig.get_path("stdlib") in got
    src = str(Path(launchd.__file__).resolve().parents[1])
    if src in got:  # only through a .pth of this python (an editable install)
        assert any(src in launchd.pth_dirs(d) for d in got)


# --------------------------------------------------------------------------- env and plists


def test_launch_env_carries_only_the_orch_directory(from_source):
    environ = {**ENV, "PYTHONPATH": "/evil:" + SRC, "PYTHONHOME": "/evil"}
    env = launchd.launch_env(environ)
    assert env["PYTHONPATH"] == SRC and "PYTHONHOME" not in env
    # a caller's extra keys cannot bring the parent's PYTHONPATH back
    assert launchd.launch_env(environ, extra_keys=("PYTHONPATH",))["PYTHONPATH"] == SRC


def test_launch_env_has_no_pythonpath_when_orch_is_installed(monkeypatch):
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: None)
    env = launchd.launch_env({**ENV, "PYTHONPATH": SRC})
    assert "PYTHONPATH" not in env
    assert env == {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home", "LANG": "ko_KR.UTF-8"}


def test_launch_env_refuses_an_unusable_orch_directory(monkeypatch):
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: "/x\n/y")
    with pytest.raises(LaunchdError) as ei:
        launchd.launch_env(ENV)
    assert "PYTHONPATH" in ei.value.message_ko


def test_plists_and_the_check_carry_the_orch_directory(paths, tmp_path, from_source):
    run = Runner()
    agents = tmp_path / "la"
    rep = launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501)
    assert rep.ok
    for plist in agents.glob("*.plist"):
        env = plistlib.loads(plist.read_bytes())["EnvironmentVariables"]
        assert env["PYTHONPATH"] == SRC, plist.name
    argv, kw = run.calls[0]
    assert argv == IMPORT_CHECK and kw["env"]["PYTHONPATH"] == SRC and kw["cwd"] == "/"
    assert kw["env"] == launchd.launch_env(ENV)


def test_detached_manager_and_its_check_carry_the_orch_directory(paths, from_source):
    calls: list = []

    class Proc:
        pid = 4242
        returncode = 0

        def communicate(self, timeout=None):
            return ORCH_IMPORTED, b""

    def popen(argv, **kw):
        calls.append((list(argv), kw))
        return Proc()

    assert launchd.start_detached(paths, python=PY, popen=popen, environ=ENV) == 4242
    (check, check_kw), (start, start_kw) = calls
    assert check == IMPORT_CHECK and check_kw["cwd"] == "/" and check_kw["start_new_session"] is True
    assert start == [PY, "-m", "orch.manager"]
    assert check_kw["env"] == start_kw["env"] and start_kw["env"]["PYTHONPATH"] == SRC


# --------------------------------------------------------------------------- the import check


def test_failed_import_check_refuses_before_writing_anything(paths, tmp_path, from_source):
    run = Runner(subprocess.CompletedProcess(IMPORT_CHECK, 1, b"", NO_ORCH.encode()))
    agents = tmp_path / "la"
    with pytest.raises(LaunchdError) as ei:
        launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501)
    msg = ei.value.message_ko
    assert "orch를 불러오지 못합니다" in msg and "No module named 'orch'" in msg
    # names both fixes (a uv environment has no pip) first: the home screen cuts at 200
    assert "uv pip install --python" in msg[:200] and "-m pip install -e" in msg[:200]
    assert msg.index("pip install") < msg.index("No module named") < msg.index(PY)
    assert "Traceback" not in msg
    assert run.argvs() == [IMPORT_CHECK]  # already with this orch's folder: no second run, no launchctl
    assert not agents.exists() and not paths.state_root.exists()


# --------------------------------------------------------------------------- the copy it imports


def test_check_that_finds_another_copy_carries_this_orchs_folder(paths, tmp_path, guessed_installed):
    """The guess said "installed" but the job's own search path finds an older orch first
    (the job sees another user site than this process): the jobs get this orch's folder."""
    run = Runner(answers(OTHER_ORCH))
    agents = tmp_path / "la"
    assert launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501).ok
    first, second = run.checks()
    assert "PYTHONPATH" not in first and second == {**first, "PYTHONPATH": SRC}
    for plist in agents.glob("*.plist"):
        assert plistlib.loads(plist.read_bytes())["EnvironmentVariables"] == second, plist.name
    assert [a[1] for a in run.argvs()] == ["-c", "-c", "bootout", "bootstrap", "bootout", "bootstrap"]


def test_check_that_finds_no_orch_carries_this_orchs_folder(paths, tmp_path, guessed_installed):
    """The CLI found orch through settings the job does not get (PYTHONUSERBASE, say)."""
    run = Runner(answers(subprocess.CompletedProcess(IMPORT_CHECK, 1, b"", NO_ORCH.encode())))
    agents = tmp_path / "la"
    assert launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501).ok
    for plist in agents.glob("*.plist"):
        assert plistlib.loads(plist.read_bytes())["EnvironmentVariables"]["PYTHONPATH"] == SRC


def test_detached_manager_gets_the_env_the_check_settled_on(paths, guessed_installed):
    calls: list = []

    class Proc:
        pid = 4242

        def __init__(self, out: bytes) -> None:
            self.out = out
            self.returncode = 0

        def communicate(self, timeout=None):
            return self.out, b""

    def popen(argv, **kw):
        calls.append((list(argv), kw))
        return Proc(ORCH_IMPORTED if kw["env"].get("PYTHONPATH") == SRC else OTHER_ORCH)

    assert launchd.start_detached(paths, python=PY, popen=popen, environ=ENV) == 4242
    assert [a for a, _ in calls] == [IMPORT_CHECK, IMPORT_CHECK, [PY, "-m", "orch.manager"]]
    assert calls[2][1]["env"]["PYTHONPATH"] == SRC == calls[1][1]["env"]["PYTHONPATH"]


def test_another_copy_even_with_this_orchs_folder_refuses(paths, tmp_path, guessed_installed):
    run = Runner(answers(OTHER_ORCH, with_src=OTHER_ORCH))
    with pytest.raises(LaunchdError) as ei:
        launchd.install(paths, python=PY, run=run, agents_dir=tmp_path / "la", environ=ENV, uid=501)
    msg = ei.value.message_ko
    assert "다른 위치의 orch를 불러옵니다(/old/site-packages/orch)" in msg and SRC in msg
    assert len(run.checks()) == 2 and not (tmp_path / "la").exists()


def test_check_that_prints_nothing_is_not_trusted(paths, tmp_path, guessed_installed):
    run = Runner(answers(b"", with_src=b""))
    with pytest.raises(LaunchdError) as ei:
        launchd.install(paths, python=PY, run=run, agents_dir=tmp_path / "la", environ=ENV, uid=501)
    assert "어느 orch를 불러왔는지 알려 주지 않았습니다" in ei.value.message_ko


def test_same_orch_through_a_symlink_needs_nothing_more(paths, tmp_path, guessed_installed):
    link = tmp_path / "site-link"
    link.symlink_to(Path(orch.__path__[0]).resolve().parent)
    run = Runner(answers(f"{link}/orch\n".encode()))
    agents = tmp_path / "la"
    assert launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501).ok
    assert len(run.checks()) == 1
    for plist in agents.glob("*.plist"):
        assert "PYTHONPATH" not in plistlib.loads(plist.read_bytes())["EnvironmentVariables"]


@pytest.mark.parametrize(
    ("check", "needle"),
    [
        (subprocess.TimeoutExpired(IMPORT_CHECK, 30), "30초 안에 끝나지 않았습니다"),
        (
            FileNotFoundError(2, "No such file or directory"),
            "실행하지 못했습니다 (No such file or directory)",
        ),
        (subprocess.CompletedProcess(IMPORT_CHECK, 1, b"", b""), "종료 코드 1"),
    ],
)
def test_import_check_that_cannot_run_refuses_too(paths, tmp_path, check, needle, guessed_installed):
    run = Runner(check)
    with pytest.raises(LaunchdError) as ei:
        launchd.install(paths, python=PY, run=run, agents_dir=tmp_path / "la", environ=ENV, uid=501)
    assert needle in ei.value.message_ko
    assert not (tmp_path / "la").exists()
    # a python that ran and failed is tried once more with this orch's folder; one that did not run is not
    assert len(run.checks()) == (2 if isinstance(check, subprocess.CompletedProcess) else 1)


def test_failed_import_check_starts_no_detached_manager(paths, from_source):
    calls: list = []

    class Failed:
        pid = 99
        returncode = 1

        def communicate(self, timeout=None):
            return b"", NO_ORCH.encode()

    def popen(argv, **kw):
        calls.append(list(argv))
        return Failed()

    with pytest.raises(LaunchdError) as ei:
        launchd.start_detached(paths, python=PY, popen=popen, environ=ENV)
    assert "No module named 'orch'" in ei.value.message_ko
    assert calls == [IMPORT_CHECK] and not paths.state_root.exists()


# --------------------------------------------------------------------------- log error line


def test_first_error_line_skips_the_traceback_frames():
    assert launchd.first_error_line(NO_ORCH) == "ModuleNotFoundError: No module named 'orch'"
    runpy = (
        "/venv/bin/python: Error while finding module specification for 'orch.manager' "
        "(ModuleNotFoundError: No module named 'orch')"
    )
    assert launchd.first_error_line("starting\n" + runpy + "\n") == runpy
    assert launchd.first_error_line("PermissionError: [Errno 1] Operation not permitted: '/x'") is not None
    assert launchd.first_error_line("all good\n") is None


def test_log_error_line_reads_only_what_came_after_the_start(tmp_path):
    log = tmp_path / "manager.out.log"
    log.write_text("OldError: from an earlier run\n")
    start = launchd.log_size(log)
    assert launchd.log_error_line(log, start=start) is None  # nothing new yet
    with log.open("a") as f:
        f.write("관리 프로그램 시작\n" + NO_ORCH * 3)
    assert launchd.log_error_line(log, start=start) == "ModuleNotFoundError: No module named 'orch'"
    assert launchd.log_error_line(log) == "OldError: from an earlier run"
    # no error-looking line: the last line; a truncated log is read from its beginning
    log.write_text("관리 프로그램이 이미 실행 중입니다\n")
    assert launchd.log_error_line(log, start=start + 1000) == "관리 프로그램이 이미 실행 중입니다"


def test_log_error_line_reads_the_end_of_a_long_log_and_redacts(tmp_path):
    log = tmp_path / "manager.out.log"
    secret = "sk-ant-oat01-" + "Zq9x" * 10
    log.write_text("x" * 100_000 + "\n" + f"RuntimeError: token {secret}\n")
    line = launchd.log_error_line(log)
    assert line is not None and line.startswith("RuntimeError") and secret not in line


def test_log_error_line_does_not_follow_a_symlink(tmp_path):
    target = tmp_path / "elsewhere.txt"
    target.write_text("SecretError: not the log\n")
    log = tmp_path / "manager.out.log"
    log.symlink_to(target)
    assert launchd.log_error_line(log) is None and launchd.log_size(log) == 0
    assert launchd.log_error_line(tmp_path / "missing.log") is None


# --------------------------------------------------------------------------- setup guide


class OrderedIO(FakeIO):
    """FakeIO that remembers, for each write, whether the manager had answered by then."""

    def __init__(self, answers, client) -> None:
        super().__init__(answers)
        self.client = client
        self.answered_at: list[tuple[str, bool]] = []

    def write(self, text: str) -> None:
        super().write(text)
        self.answered_at.append((text, any(op == "status" for op, _ in self.client.calls)))


def _at_resident(paths) -> None:
    control_init(paths)
    save_state(paths, {s: "done" for s in STEPS[: STEPS.index("resident")]})


def _rig_whose_manager_stays_down(paths, log_text: str) -> Rig:
    rig = Rig(paths)

    def install(pp, *, label_prefix):
        rig.installed.append(pp)
        rig.prefixes.append(label_prefix)
        log = launchd.manager_log(pp)
        log.parent.mkdir(parents=True, exist_ok=True)
        with log.open("a") as f:  # what launchd's manager writes before it dies
            f.write(log_text)

        class Report:
            errors = ()

        return Report()

    rig.install = install  # type: ignore[method-assign]
    return rig


def test_resident_step_does_not_claim_a_manager_that_never_answers(paths):
    _at_resident(paths)
    log = launchd.manager_log(paths)
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_text("OldError: an earlier run\n")
    rig = _rig_whose_manager_stays_down(paths, NO_ORCH)
    t0 = rig.clock.t
    io = FakeIO(["", "n", "n"])  # register; then later; policy later too
    assert SetupGuide(paths, io, rig.deps()).run() is True
    text = io.text()
    assert rig.installed == [paths]
    assert f"최대 {int(MANAGER_FIRST_START_WAIT_S)}초" in text
    assert f"{int(MANAGER_FIRST_START_WAIT_S)}초 안에 답하지 않았습니다" in text
    assert str(log) in text
    assert "기록 끝부분의 첫 오류: ModuleNotFoundError: No module named 'orch'" in text
    assert "OldError" not in text  # only what the new manager wrote
    assert "파일 및 폴더" in text and "허용" in text
    assert "곧 뜹니다" not in text and "관리 프로그램이 떴습니다" not in text
    assert rig.clock.t - t0 >= MANAGER_FIRST_START_WAIT_S  # it really waited
    assert load_state(paths)["resident"] == "skipped"  # registered, never seen answering
    assert "관리 프로그램이 떠 있지 않아 반영하지 못했습니다" in text


def test_resident_step_waits_again_and_is_done_once_the_manager_answers(paths):
    _at_resident(paths)
    rig = _rig_whose_manager_stays_down(paths, "")

    def allow_and_retry() -> str:  # the person allowed python in System Settings
        rig.client.down = False
        return ""

    io = OrderedIO(["", Line(allow_and_retry), b"\r"], rig.client)
    assert SetupGuide(paths, io, rig.deps()).run() is True
    text = io.text()
    assert "등록한 뒤로 관리 프로그램이 기록에 남긴 것이 없습니다" in text
    assert text.index("답하지 않았습니다") < text.index("관리 프로그램이 떴습니다")
    said = [answered for t, answered in io.answered_at if "관리 프로그램이 떴습니다" in t]
    assert said == [True]  # said only after the manager answered
    assert load_state(paths)["resident"] == "done"
    assert "policy_apply" in rig.client.ops()


def test_resident_step_success_is_said_only_after_the_manager_answers(paths):
    _at_resident(paths)
    rig = _rig_whose_manager_stays_down(paths, "")
    sleeps: list[float] = []

    def sleep(s: float) -> None:
        sleeps.append(s)
        rig.clock.t += s
        if len(sleeps) == 4:  # launchd brought it up a couple of seconds later
            rig.client.down = False

    deps = rig.deps()
    deps.sleep = sleep
    io = OrderedIO(["", b"\r"], rig.client)
    assert SetupGuide(paths, io, deps).run() is True
    assert len(sleeps) == 4
    waiting = [answered for t, answered in io.answered_at if "기다립니다" in t]
    up = [answered for t, answered in io.answered_at if "관리 프로그램이 떴습니다" in t]
    assert waiting == [False] and up == [True]
    assert load_state(paths)["resident"] == "done"


def test_resident_step_shows_the_whole_import_refusal(paths):
    _at_resident(paths)
    rig = Rig(paths)
    refusal = launchd._import_refusal_ko(
        "/" + "p" * 120 + "/bin/python", "ModuleNotFoundError: No module named 'orch'"
    )
    assert len(refusal) > 200

    def install(pp, *, label_prefix):
        raise LaunchdError(refusal)

    rig.install = install  # type: ignore[method-assign]
    io = FakeIO(["", "q"])
    assert SetupGuide(paths, io, rig.deps()).run() is False
    text = io.text()
    assert "등록하지 못했습니다" in text and "uv pip install" in text and "/bin/python" in text
    assert "resident" not in load_state(paths)


# --------------------------------------------------------------------------- a real interpreter


def test_jobs_import_orch_with_no_pythonpath_from_the_test(tmp_path):
    """The child gets exactly launch_env, built from an environment without PYTHONPATH:
    whatever let this test process import orch (pytest's ``pythonpath = src``, a
    PYTHONPATH, an install), launch_env alone must make the jobs import it. Unlike
    tests/test_manager_recovery.py, nothing here puts ``src`` on the child's path."""
    state = tmp_path / ("s" * 110)  # too long for the socket: the manager exits before any side effect
    environ = {
        "PATH": "/usr/bin:/bin",
        "HOME": os.environ.get("HOME", "/"),
        "ORCH_CONFIG_HOME": str(tmp_path / "c"),
        "ORCH_STATE_HOME": str(state),
    }
    env = launchd.launch_env(environ)
    assert set(env) <= {"PATH", "HOME", "LANG", "ORCH_CONFIG_HOME", "ORCH_STATE_HOME", "PYTHONPATH"}
    import orch

    if "PYTHONPATH" in env:  # carried: exactly the directory of the imported package
        assert env["PYTHONPATH"] == str(Path(orch.__path__[0]).resolve().parent)

    env = launchd._check_import(subprocess.run, sys.executable, env)  # does not raise

    def child(*args: str, e: dict[str, str] = env) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, *args], env=e, cwd="/", capture_output=True, timeout=60)

    cp = child("-c", "import orch; print(orch.__path__[0])")
    assert cp.returncode == 0, cp.stderr.decode()[-2000:]
    assert Path(cp.stdout.decode().strip()).resolve() == Path(orch.__path__[0]).resolve()  # the same orch

    from orch.manager.__main__ import EXIT_BAD_STATE_ROOT

    cp = child("-m", "orch.manager")  # the real entry point: imports everything, then stops
    assert cp.returncode == EXIT_BAD_STATE_ROOT, cp.stderr.decode()[-2000:]
    cp = child("-m", "orch.manager.watch")  # no manager lock in that root: nothing to do
    assert cp.returncode == 0, cp.stderr.decode()[-2000:]

    if "PYTHONPATH" in env:  # the gap this covers: without it the jobs miss this orch
        bare = {k: v for k, v in env.items() if k != "PYTHONPATH"}
        cp = child("-c", "import orch; print(orch.__path__[0])", e=bare)
        if cp.returncode == 0:  # another copy (an older install): not the code the CLI runs
            assert Path(cp.stdout.decode().strip()).resolve() != Path(orch.__path__[0]).resolve()
        else:
            assert b"No module named 'orch'" in cp.stderr


def _stub_orch(root: Path) -> Path:
    """An older orch with an empty manager and watchdog under ``root``."""
    (root / "orch" / "manager").mkdir(parents=True)
    for rel in ("orch/__init__.py", "orch/manager/__init__.py", "orch/manager/watch.py"):
        (root / rel).write_text("")
    return root / "orch"


def _imported_by(env: dict[str, str]) -> Path:
    cp = subprocess.run(
        [sys.executable, "-c", "import orch; print(orch.__path__[0])"],
        env=env,
        cwd="/",
        capture_output=True,
        timeout=60,
    )
    assert cp.returncode == 0, cp.stderr.decode()[-2000:]
    return Path(cp.stdout.decode().strip()).resolve()


def test_real_check_replaces_another_copy_with_this_orch(tmp_path):
    """A real python whose job env finds another orch first (a wrong guess) imports fine,
    so only the printed folder shows it is not this orch: the check settles on this one."""
    old = tmp_path / "old"
    _stub_orch(old)
    env = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LANG": "C.UTF-8", "PYTHONPATH": str(old)}
    assert _imported_by(env) == (old / "orch").resolve()  # what an import-only check accepted
    got = launchd._check_import(subprocess.run, sys.executable, env)
    assert got == {**env, "PYTHONPATH": SRC}
    assert _imported_by(got) == Path(orch.__path__[0]).resolve()


def test_real_check_with_another_orch_in_the_jobs_user_site(tmp_path, monkeypatch):
    """The review's case: the job's HOME holds a user site with an older orch, which this
    process may not see (PYTHONUSERBASE, -s). Only a python with a user site can show it."""
    home = tmp_path / "h"
    home.mkdir()
    environ = {"PATH": "/usr/bin:/bin", "HOME": str(home), "LANG": "C.UTF-8"}
    code = "import site; print(site.ENABLE_USER_SITE); print(site.getusersitepackages())"
    probe = subprocess.run(
        [sys.executable, "-c", code],
        env=environ,
        cwd="/",
        capture_output=True,
        text=True,
        timeout=60,
    )
    enabled, usersite = probe.stdout.splitlines()[:2]
    if enabled != "True":
        pytest.skip("this python has no user site (a virtual environment)")
    stub = _stub_orch(Path(usersite))
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: None)  # the guess missed it
    env = launchd.launch_env(environ)
    assert _imported_by(env) == stub.resolve()
    got = launchd._check_import(subprocess.run, sys.executable, env)
    assert got["PYTHONPATH"] == SRC and _imported_by(got) == Path(orch.__path__[0]).resolve()
