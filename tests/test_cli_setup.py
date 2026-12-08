"""The first-run setup guide (DESIGN §18.1 '처음 실행', §19.4): resumable, injected runners only."""

from __future__ import annotations

import json
import os
import re
import stat
import subprocess

import pytest

from cli_fakes import FAKE_TOKEN, Clock, FakeClient, FakeIO, Line, err_of, make_ctx, short_paths
from orch.cli.commands import run
from orch.cli.setup import (
    STATE_FILE,
    STEPS,
    AgyLoginCheck,
    SetupDeps,
    SetupGuide,
    check_control,
    load_state,
    needs_setup,
    save_state,
)
from orch.control.init import init as control_init
from orch.creds import keychain_add_argv
from orch.human.protocol import Op, validate_args
from orch.owner_names import OwnerNames, load_local

PLAN = "ef" * 32


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


OK_AGY = AgyLoginCheck("ok")
GITHUB = OwnerNames(kind="github", name="Octo-Cat", via="gh")


class Rig:
    """Injected runners for the guide; the fake manager comes up when started.

    ``agy``: results of the agy login check, in order; the last one repeats.
    """

    def __init__(
        self,
        paths,
        *,
        up: bool = False,
        keychain_rc: int = 0,
        agy: list[AgyLoginCheck] | None = None,
        names: OwnerNames = GITHUB,
    ) -> None:
        self.paths = paths
        self.clock = Clock()
        self.client = FakeClient(
            {
                "policy_diff": {
                    "plan_hash": PLAN,
                    "changed": True,
                    "diff": "--- a/hosts.toml\n+++ b/hosts.toml\n+x",
                }
            },
            down=not up,
        )
        self.attached: list[list[str]] = []
        self.installed: list = []
        self.prefixes: list[str] = []
        self.started: list = []
        self.keychain_rc = keychain_rc
        self.inits = 0
        self.agy = list(agy or [OK_AGY])
        self.agy_checks = 0
        self.names = names
        self.detections = 0

    def init(self, paths):
        self.inits += 1
        return control_init(paths)

    def run_attached(self, argv):
        self.attached.append(list(argv))
        return self.keychain_rc

    def install(self, paths, *, label_prefix):
        self.installed.append(paths)
        self.prefixes.append(label_prefix)
        self.client.down = False

        class Report:
            errors = ()

        return Report()

    def start(self, paths):
        self.started.append(paths)
        self.client.down = False
        return 4242

    def sleep(self, s):
        self.clock.t += s

    def check_agy(self) -> AgyLoginCheck:
        self.agy_checks += 1
        return self.agy.pop(0) if len(self.agy) > 1 else self.agy[0]

    def detect_names(self) -> OwnerNames:
        self.detections += 1
        return self.names

    def deps(self) -> SetupDeps:
        return SetupDeps(
            init=self.init,
            run_attached=self.run_attached,
            install_launchd=self.install,
            start_manager=self.start,
            client=lambda: self.client,
            clock=self.clock,
            sleep=self.sleep,
            detect_names=self.detect_names,
            check_agy=self.check_agy,
            login_agy=getattr(self, "login_agy", None),
            login_agy_plan=getattr(self, "login_agy_plan", list),
            uid=501,
        )

    def guide(self, answers) -> tuple[SetupGuide, FakeIO]:
        io = FakeIO(answers)
        return SetupGuide(self.paths, io, self.deps()), io


def fix_control_files(paths) -> str:
    aliases = paths.control_file("aliases.toml")
    text = aliases.read_text()
    aliases.write_text(re.sub(r'(\[harness\.agy\.default\]\n(?:#.*\n)*model = )""', r'\1"gemini-x"', text))
    hosts = paths.control_file("hosts.toml")
    text = hosts.read_text()
    hosts.write_text(
        re.sub(r"(\[hosts\.docker_local\]\nkind = \"docker_local\"\nenabled = )false", r"\1true", text)
    )
    return ""  # the Enter that asks for a re-check


def test_guide_resumes_across_runs(paths):
    rig = Rig(paths, agy=[AgyLoginCheck("failed", "종료 코드 1: not logged in"), OK_AGY])
    assert needs_setup(paths)

    # run 1: init, token (issue date: Enter is today), then leave at the agy step (its check failed)
    guide, io = rig.guide(["", "", "q"])
    assert guide.run() is False
    assert rig.inits == 1
    assert rig.attached == [keychain_add_argv("claude-setup-token")]
    assert load_state(paths) == {"init": "done", "claude_token": "done"}
    st = os.lstat(paths.state_root / STATE_FILE)
    assert stat.S_IMODE(st.st_mode) == 0o600
    assert "남은 단계부터" in io.text()
    assert rig.client.calls == []  # manager down: nothing sent, the keychain has the token
    assert needs_setup(paths)

    # run 2: picks up at agy (checked, no question); fixes the control files; no
    # LaunchAgents; starts the manager; applies
    guide, io = rig.guide([Line(lambda: fix_control_files(paths)), "n", "y", b"\r"])
    assert guide.run() is True
    assert rig.agy_checks == 2 and "agy 로그인을 확인했습니다" in io.text()
    assert rig.inits == 1 and len(rig.attached) == 1  # done steps are not repeated
    assert rig.installed == []  # the person said n to LaunchAgents
    assert rig.started == [paths]
    assert [c for c in rig.client.calls if c[0] != "status"] == [
        ("policy_diff", {}),
        ("policy_apply", validate_args(Op.POLICY_APPLY, {"plan_hash": PLAN})),
    ]
    text = io.text()
    assert str(paths.control_file("aliases.toml")) in text and str(paths.control_file("hosts.toml")) in text
    assert "[ ] agy 모델 이름" in text and "[x] agy 모델 이름" in text
    assert set(load_state(paths)) == set(STEPS)
    assert not needs_setup(paths)

    # run 3: nothing left to ask
    guide, io = rig.guide([])
    assert guide.run() is True


def test_launch_agents_only_after_explicit_yes(paths):
    rig = Rig(paths)
    control_init(paths)
    save_state(
        paths, {"init": "done", "claude_token": "done", "agy_login": "done", "control_files": "skipped"}
    )
    guide, io = rig.guide(["y", b"\r"])
    assert guide.run() is True
    assert rig.installed == [paths] and rig.started == []
    assert rig.prefixes == ["io.github.octo-cat"]
    assert load_state(paths)["resident"] == "done"


def test_put_off_steps_count_as_handled(paths):
    rig = Rig(paths, agy=[AgyLoginCheck("failed", "x")])
    guide, io = rig.guide(["n", "s", "n", "n", "", "n"])
    assert guide.run() is True
    assert load_state(paths) == {
        "init": "done",
        "claude_token": "skipped",
        "agy_login": "skipped",
        "control_files": "skipped",
        "cli": "skipped",  # DN-27: no CLI check in this rig
        "resident": "skipped",
        "policy": "skipped",
    }
    assert rig.attached == [] and rig.started == [] and rig.installed == []


def test_token_step_tells_running_manager(paths):
    rig = Rig(paths, up=True)
    guide, io = rig.guide(["", "", "q"])
    assert guide.run() is False
    assert ("cred_add", validate_args(Op.CRED_ADD, {"kind": "claude-setup-token"})) in rig.client.calls


def test_token_step_keychain_failure_retries(paths):
    rig = Rig(paths, keychain_rc=1)
    guide, io = rig.guide(["", "n", "q"])
    assert guide.run() is False
    assert len(rig.attached) == 1
    assert load_state(paths)["claude_token"] == "skipped"


def test_pasted_token_is_not_kept(paths):
    rig = Rig(paths)
    guide, io = rig.guide([FAKE_TOKEN, "q"])
    assert guide.run() is False
    assert FAKE_TOKEN not in io.text()
    assert "비밀값처럼 보여" in io.text()
    state_text = (paths.state_root / STATE_FILE).read_text()
    assert FAKE_TOKEN not in state_text
    assert rig.attached == []


def test_closed_terminal_does_not_loop_forever(paths):
    rig = Rig(paths, keychain_rc=1)
    control_init(paths)
    save_state(paths, {"init": "done"})
    guide, io = rig.guide([""] * 40)
    assert guide.run() is False  # gave up after a bounded number of tries
    assert len(rig.attached) == 10


def test_policy_step_waits_for_started_manager(paths):
    rig = Rig(paths)
    control_init(paths)
    save_state(paths, {s: "done" for s in STEPS[:4]})

    def start_late(pp):
        rig.started.append(pp)
        return 7  # the manager answers only after a few sleeps

    sleeps = []

    def sleep(s):
        sleeps.append(s)
        rig.clock.t += s
        if len(sleeps) == 3:
            rig.client.down = False

    deps = rig.deps()
    deps.start_manager = start_late
    deps.sleep = sleep
    io = FakeIO(["n", "y", b"\r"])
    assert SetupGuide(paths, io, deps).run() is True
    assert len(sleeps) == 3
    assert "policy_apply" in rig.client.ops()


def test_state_file_refuses_symlink(paths, tmp_path):
    paths.state_root.mkdir(parents=True)
    victim = tmp_path / "victim.json"
    victim.write_text(json.dumps({"v": 1, "steps": {s: "done" for s in STEPS}}))
    os.symlink(victim, paths.state_root / STATE_FILE)
    assert load_state(paths) == {}
    save_state(paths, {"init": "done"})
    assert not (paths.state_root / STATE_FILE).is_symlink()
    assert json.loads(victim.read_text())["steps"]["policy"] == "done"


def test_check_control_on_templates(paths):
    control_init(paths)
    check = check_control(paths)
    assert not check.agy_model_ok and not check.r2_ok and not check.ok
    fix_control_files(paths)
    check = check_control(paths)
    assert check.agy_model_ok and check.r2_ok and check.ok, check.errors


def test_orch_without_tty_never_starts_the_guide(paths):
    ctx = make_ctx(paths, interactive=False, client=FakeClient(down=True))
    assert run([], ctx) == 3
    assert not paths.state_root.exists()
    assert "상태를 읽을 수 없습니다" in err_of(ctx)


# --------------------------------------------------------------------------- agy login (owner decision 5)


def _at(paths, step: str) -> None:
    control_init(paths)
    save_state(paths, {s: "done" for s in STEPS[: STEPS.index(step)]})


def test_agy_step_done_when_the_check_passes(paths):
    _at(paths, "agy_login")
    rig = Rig(paths)
    guide, io = rig.guide(["q"])  # the next question (control files) leaves
    assert guide.run() is False
    assert rig.agy_checks == 1 and load_state(paths)["agy_login"] == "done"
    assert "모델을 부르지 않아" in io.text()


def test_agy_step_failure_says_why_and_retries(paths):
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("failed", "종료 코드 1: please log in"), OK_AGY])
    guide, io = rig.guide(["y", "r", "q"])  # "y" is not an answer here any more
    assert guide.run() is False
    text = io.text()
    assert "확인하지 못했습니다: 종료 코드 1: please log in" in text
    # orch's own login home (owner decision 2026-12-07): the command that logs it in
    assert "orch 전용 agy 로그인 홈" in text and "orch-p0 agy-login" in text and "다시 골라 주세요" in text
    assert rig.agy_checks == 2 and load_state(paths)["agy_login"] == "done"


def test_agy_step_can_log_in_from_the_guide(paths):
    """With a login runner, "l" says what it will do, runs it, then checks again."""
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("failed", "로그인 필요"), OK_AGY])
    ran: list[str] = []
    rig.login_agy = lambda: ran.append("login") or 0
    rig.login_agy_plan = lambda: ["agy 로그인 홈 1: /x", "실행: HOME=/x agy"]
    guide, io = rig.guide(["l", "q"])
    assert guide.run() is False
    text = io.text()
    assert ran == ["login"] and "l 지금 로그인" in text and "실행: HOME=/x agy" in text
    assert "종료 코드 0" in text
    assert rig.agy_checks == 2 and load_state(paths)["agy_login"] == "done"


def test_agy_step_skip_is_recorded_unverified(paths):
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("failed", "x")])
    guide, io = rig.guide(["s", "q"])
    assert guide.run() is False
    assert load_state(paths)["agy_login"] == "skipped"
    assert "관리 프로그램이 나중에 다시 확인" in io.text()


def test_agy_step_that_cannot_tell_suggests_retry_not_login(paths):
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("unknown", "agy usage가 사용량 정보를 돌려주지 않았습니다"), OK_AGY])
    guide, io = rig.guide(["r", "q"])
    assert guide.run() is False
    text = io.text()
    assert "로그인 여부를 알 수 없습니다: agy usage가 사용량 정보를" in text
    assert "다시 확인해 보세요" in text and "orch-p0 agy-login" not in text
    assert rig.agy_checks == 2 and load_state(paths)["agy_login"] == "done"


def test_agy_step_that_cannot_tell_can_be_skipped_unverified(paths):
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("unknown", "30초 안에 답하지 않았습니다")])
    guide, io = rig.guide(["s", "q"])
    assert guide.run() is False
    assert load_state(paths)["agy_login"] == "skipped"
    assert "확인하지 않은 것으로 적어 두고" in io.text()


def test_agy_check_default_cannot_tell(paths):
    rig = Rig(paths)
    deps = SetupDeps(  # no check_agy given: the default runs nothing and cannot tell
        init=rig.init,
        run_attached=rig.run_attached,
        install_launchd=rig.install,
        start_manager=rig.start,
        client=lambda: rig.client,
        clock=rig.clock,
        sleep=rig.sleep,
    )
    res = deps.check_agy()
    assert res.state == "unknown" and not res.ok


def test_agy_step_missing_agy_says_so(paths):
    _at(paths, "agy_login")
    rig = Rig(paths, agy=[AgyLoginCheck("missing", "PATH에 agy가 없습니다")])
    guide, io = rig.guide(["q"])
    assert guide.run() is False
    assert "agy를 찾지 못했습니다" in io.text()
    assert "agy_login" not in load_state(paths)


# --------------------------------------------------------------------------- resident: names and labels


def test_resident_shows_labels_and_stores_names_even_without_launchd(paths):
    _at(paths, "resident")
    rig = Rig(paths)
    guide, io = rig.guide(["n", "", "n"])  # no LaunchAgents, no start, policy later
    assert guide.run() is True
    text = io.text()
    assert "io.github.octo-cat.agent-orchestrator.manager" in text
    assert "io.github.octo-cat.agent-orchestrator.watchdog" in text
    assert "60초마다" in text and "launchctl bootout gui/501/" in text
    assert "GitHub 로그인 Octo-Cat에서 정함" in text
    assert "Octo-Cat <Octo-Cat@users.noreply.github.com>" in text
    assert rig.installed == [] and rig.detections == 1
    local = load_local(paths)
    assert local is not None and local.label_prefix == "io.github.octo-cat"
    assert local.identity.email == "Octo-Cat@users.noreply.github.com"
    # the guide's progress and the names live in one file; neither drops the other
    obj = json.loads((paths.state_root / STATE_FILE).read_text())
    assert obj["names"]["label_prefix"] == "io.github.octo-cat" and obj["steps"]["resident"] == "skipped"


def test_resident_prefix_can_be_changed_and_is_validated(paths):
    _at(paths, "resident")
    rig = Rig(paths, names=OwnerNames(kind="computer", name="desk-1", via="scutil"))
    guide, io = rig.guide(["e", "../evil", "com.example.me", "", b"\r"])
    assert guide.run() is True
    text = io.text()
    assert "local.desk-1.agent-orchestrator.manager" in text  # first shown
    assert "이 컴퓨터 이름 desk-1에서 정함" in text and "desk-1 <orch@desk-1.local>" in text
    assert "쓸 수 없는 앞부분입니다" in text
    assert "com.example.me.agent-orchestrator.watchdog" in text and "직접 정함" in text
    assert rig.prefixes == ["com.example.me"]
    local = load_local(paths)
    assert local is not None and local.label_prefix == "com.example.me"
    assert local.identity.name == "desk-1"  # the commit identity keeps the detected name


def test_resident_reuses_stored_names_and_never_passes_the_library_default(paths):
    _at(paths, "resident")
    rig = Rig(paths)
    guide, io = rig.guide(["e", "", "q"])  # Enter keeps the prefix; then leave
    assert guide.run() is False
    guide, io = rig.guide(["", b"\r"])
    assert guide.run() is True
    assert rig.detections == 1  # stored after the first run
    assert rig.prefixes == ["io.github.octo-cat"] and "dev" not in rig.prefixes


# --------------------------------------------------------------------------- control files: R2 advice


def test_control_checklist_recommends_mac_docker_and_calls_remote_optional(paths):
    _at(paths, "control_files")
    rig = Rig(paths)
    guide, io = rig.guide(["q"])
    assert guide.run() is False
    text = io.text()
    assert "docker_local)를 먼저 켜기를 권합니다" in text
    assert "클라우드 VM이나 개인 서버" in text and "선택입니다" in text
    assert "root와 같은 권한" in text
    fix_control_files(paths)
    from orch.cli.setup import control_checklist

    assert not any("권합니다" in line for line in control_checklist(paths, check_control(paths)))


def test_hosts_template_guidance_keeps_defaults(paths):
    import tomllib

    control_init(paths)
    text = paths.control_file("hosts.toml").read_text()
    data = tomllib.loads(text)
    assert set(data["hosts"]) == {"mac", "docker_local"}  # the remote block stays commented out
    assert data["hosts"]["docker_local"]["enabled"] is False
    assert "권합니다" in text and "선택" in text and "개인 서버" in text and "root" in text


# --------------------------------------------------------------------------- check_agy_login


class AgyRun:
    """Fake runner for `agy usage`: records the call, answers with a CompletedProcess or raises."""

    def __init__(self, rc: int = 0, stdout: str = "", stderr: str = "", exc: BaseException | None = None):
        self.rc, self.stdout, self.stderr, self.exc = rc, stdout, stderr, exc
        self.calls: list[tuple[list[str], dict]] = []

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        if self.exc is not None:
            raise self.exc
        return subprocess.CompletedProcess(argv, self.rc, self.stdout.encode(), self.stderr.encode())


USAGE_JSON = json.dumps(
    {
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {"groups": [{"name": "g", "buckets": [{"window": "weekly", "remaining_fraction": 0.4}]}]},
        },
    }
)


@pytest.fixture
def agy_env(tmp_path):
    """A PATH holding a stub file named agy (never executed: the runner is fake), and
    orch's agy login home (owner decision 2026-12-07)."""
    bindir = tmp_path / "bin"
    bindir.mkdir()
    stub = bindir / "agy"
    stub.write_text("#!/bin/sh\nexit 97\n")
    stub.chmod(0o755)
    home = tmp_path / "home"
    home.mkdir()
    login_home = tmp_path / "agy-homes" / "1"
    login_home.mkdir(parents=True)
    environ = {"PATH": str(bindir), "HOME": str(home), "LANG": "C.UTF-8"}
    return environ, os.path.realpath(stub), login_home


def test_check_agy_login_ok_runs_the_adapter_argv(agy_env):
    from orch.adapters.agy import AUTOUPDATE_ENV, AgyAdapter
    from orch.cli.setup import check_agy_login

    environ, exe, login_home = agy_env
    run = AgyRun(stdout=USAGE_JSON)
    assert check_agy_login(run, environ=environ, home=login_home, timeout=7.0) == AgyLoginCheck("ok")
    ((argv, kw),) = run.calls
    assert argv == list(AgyAdapter.usage_argv(exe)) == [exe, "usage", "--output-format", "json"]
    assert kw["timeout"] == 7.0 and kw["stdin"] == subprocess.DEVNULL and kw["check"] is False
    # in orch's login home, never the person's own HOME
    assert kw["env"]["HOME"] == str(login_home) and kw["cwd"] == str(login_home)
    assert AUTOUPDATE_ENV.items() <= kw["env"].items()


def test_check_agy_login_without_a_login_home_runs_nothing(agy_env, tmp_path):
    from orch.cli.setup import check_agy_login

    environ, _, _ = agy_env
    run = AgyRun(stdout=USAGE_JSON)
    res = check_agy_login(run, environ=environ, home=tmp_path / "agy-homes" / "9")
    assert res.state == "failed" and "로그인 홈이 아직 없습니다" in res.reason_ko and run.calls == []


def test_check_agy_login_in_a_home_another_orch_run_holds_runs_nothing(agy_env):
    """One agy per login home, also against the manager's runs (DN-20): "unknown", never
    "failed" (the home may well be logged in)."""
    from orch import homelock
    from orch.cli.setup import check_agy_login

    environ, _, login_home = agy_env
    run = AgyRun(stdout=USAGE_JSON)
    with homelock.hold(login_home):
        res = check_agy_login(run, environ=environ, home=login_home)
    assert res.state == "unknown" and "orch" in res.reason_ko and run.calls == []
    assert check_agy_login(run, environ=environ, home=login_home) == AgyLoginCheck("ok")


@pytest.mark.parametrize(
    ("run", "state", "needle"),
    [
        (
            AgyRun(rc=1, stderr="\nError: not signed in. Run agy to log in. token=" + FAKE_TOKEN + "\n"),
            "failed",
            "not signed in",
        ),
        # Cannot tell, as the manager's check: never "not logged in" (owner decision 5).
        # M1: offline during setup is no reason to log in again.
        (
            AgyRun(rc=1, stderr="dial tcp: lookup cloudcode-pa.googleapis.com: no such host\n"),
            "unknown",
            "종료 코드 1: dial tcp",
        ),
        (
            AgyRun(rc=3, stderr="\n auth failed token=" + FAKE_TOKEN + "\n"),
            "unknown",
            "종료 코드 3: auth failed",
        ),
        (AgyRun(rc=0, stdout="not json"), "unknown", "출력을 읽지 못했습니다"),
        (
            AgyRun(
                rc=0, stdout='{"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": []}}}'
            ),
            "unknown",
            "사용량 정보를 돌려주지 않았습니다",
        ),
        # The guessed 1.5.24 shape (no result envelope) is unreadable, never "logged in".
        (
            AgyRun(rc=0, stdout='{"groups": [{"name": "g", "buckets": [{}]}]}'),
            "unknown",
            "출력을 읽지 못했습니다",
        ),
        (AgyRun(rc=0, stdout=""), "unknown", "출력을 읽지 못했습니다"),
        (AgyRun(exc=subprocess.TimeoutExpired(["agy"], 30)), "unknown", "30초 안에"),
        (
            AgyRun(exc=PermissionError(13, "Permission denied")),
            "unknown",
            "실행하지 못했습니다 (Permission denied)",
        ),
    ],
)
def test_check_agy_login_failures_are_short_and_redacted(agy_env, run, state, needle):
    from orch.cli.setup import check_agy_login

    environ, _, login_home = agy_env
    res = check_agy_login(run, environ=environ, home=login_home, timeout=30.0)
    assert res.state == state and not res.ok
    assert needle in res.reason_ko and FAKE_TOKEN not in res.reason_ko
    assert len(res.reason_ko) <= 160


def test_check_agy_login_missing_agy_runs_nothing(tmp_path):
    from orch.cli.setup import check_agy_login

    run = AgyRun(stdout=USAGE_JSON)
    res = check_agy_login(run, environ={"PATH": str(tmp_path), "HOME": str(tmp_path)}, home=tmp_path)
    assert res.state == "missing" and run.calls == []
