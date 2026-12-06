"""The first-run setup guide (DESIGN §18.1 '처음 실행', §19.4): resumable, injected runners only."""

from __future__ import annotations

import json
import os
import re
import stat

import pytest

from cli_fakes import FAKE_TOKEN, Clock, FakeClient, FakeIO, Line, err_of, make_ctx, short_paths
from orch.cli.commands import run
from orch.cli.setup import (
    STATE_FILE,
    STEPS,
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

PLAN = "ef" * 32


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


class Rig:
    """Injected runners for the guide; the fake manager comes up when started."""

    def __init__(self, paths, *, up: bool = False, keychain_rc: int = 0) -> None:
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
        self.started: list = []
        self.keychain_rc = keychain_rc
        self.inits = 0

    def init(self, paths):
        self.inits += 1
        return control_init(paths)

    def run_attached(self, argv):
        self.attached.append(list(argv))
        return self.keychain_rc

    def install(self, paths):
        self.installed.append(paths)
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

    def deps(self) -> SetupDeps:
        return SetupDeps(
            init=self.init,
            run_attached=self.run_attached,
            install_launchd=self.install,
            start_manager=self.start,
            client=lambda: self.client,
            clock=self.clock,
            sleep=self.sleep,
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
    rig = Rig(paths)
    assert needs_setup(paths)

    # run 1: init, token, then leave at the agy step
    guide, io = rig.guide(["", "q"])
    assert guide.run() is False
    assert rig.inits == 1
    assert rig.attached == [keychain_add_argv("claude-setup-token")]
    assert load_state(paths) == {"init": "done", "claude_token": "done"}
    st = os.lstat(paths.state_root / STATE_FILE)
    assert stat.S_IMODE(st.st_mode) == 0o600
    assert "남은 단계부터" in io.text()
    assert rig.client.calls == []  # manager down: nothing sent, the keychain has the token
    assert needs_setup(paths)

    # run 2: picks up at agy; fixes the control files; no LaunchAgents; starts the manager; applies
    guide, io = rig.guide(["y", Line(lambda: fix_control_files(paths)), "n", "y", b"\r"])
    assert guide.run() is True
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
    assert load_state(paths)["resident"] == "done"


def test_put_off_steps_count_as_handled(paths):
    rig = Rig(paths)
    guide, io = rig.guide(["n", "n", "n", "n", "", "n"])
    assert guide.run() is True
    assert load_state(paths) == {
        "init": "done",
        "claude_token": "skipped",
        "agy_login": "skipped",
        "control_files": "skipped",
        "resident": "skipped",
        "policy": "skipped",
    }
    assert rig.attached == [] and rig.started == [] and rig.installed == []


def test_token_step_tells_running_manager(paths):
    rig = Rig(paths, up=True)
    guide, io = rig.guide(["", "q"])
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
