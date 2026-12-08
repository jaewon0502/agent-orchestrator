"""CLI side of the setup items: the token issue date (DN-11), the free CLI version step
(DN-27) and the launchd to-do, removal and old-prefix cleanup (DN-28). Fakes only: no
launchctl, security, claude or agy runs."""

from __future__ import annotations

import plistlib
import subprocess
import time

import pytest

from cli_fakes import FakeIO, import_check_stdout, make_ctx, short_paths
from orch import launchd, owner_names
from orch.cli import setup
from orch.cli.setup import (
    CliCheck,
    SetupGuide,
    check_cli_version,
    launchd_declined,
    load_state,
    parse_issue_date,
    save_state,
    set_launchd_declined,
)
from orch.cliver import CAPABILITIES
from orch.control.init import init as control_init
from orch.human.protocol import Op, validate_args
from orch.human.render import CliRefusedView, NoticeView
from test_cli_home import ENTER, ESC, World, make_view, paste, run_screen
from test_cli_setup import Rig

NOW = 1_800_000_000.0  # 2027-01-15
PY = "/opt/venv/bin/python"
ENV = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home", "LANG": "C.UTF-8"}


@pytest.fixture
def paths():
    with short_paths() as pp:
        yield pp


def _local_day(text: str) -> float:
    return time.mktime(time.strptime(text, "%Y-%m-%d"))


def _setup_json(paths) -> dict:
    return owner_names.read_setup_file(paths)


def _store_prefix(paths, prefix: str) -> None:
    paths.state_root.mkdir(parents=True, exist_ok=True)
    names = owner_names.OwnerNames(kind="github", name="octo", via="gh")
    owner_names.save_local(paths, owner_names.local_names_for(names, label_prefix=prefix))


class Launchctl:
    """launchctl fake: records argv; ``print`` answers ``print_rc``."""

    def __init__(self, print_rc: int = 0) -> None:
        self.argvs: list[list[str]] = []
        self.print_rc = print_rc

    def __call__(self, argv, **kw):
        self.argvs.append(list(argv))
        rc = self.print_rc if argv[1] == "print" else 0
        return subprocess.CompletedProcess(argv, rc, import_check_stdout(argv), b"")


# --------------------------------------------------------------------------- DN-11 issue date


def test_parse_issue_date():
    assert parse_issue_date("", NOW) is None and parse_issue_date("  ", NOW) is None
    assert parse_issue_date("2026-06-01", NOW) == _local_day("2026-06-01")
    for bad in ("2026/06/01", "yesterday", "2026-13-01", "q"):
        with pytest.raises(ValueError):
            parse_issue_date(bad, NOW)
    with pytest.raises(ValueError):
        parse_issue_date("2027-02-01", NOW)  # after today


def test_token_step_without_manager_keeps_the_issue_date_in_setup_json(paths):
    rig = Rig(paths)
    rig.clock.t = NOW
    # token Enter; a bad date, then a good one; leave at agy (the rig's agy check is ok,
    # so the guide goes on: quit at the control files question)
    guide, io = rig.guide(["", "2027/01/01", "2026-03-02", "q"])
    assert guide.run() is False
    assert "날짜를 읽지 못했습니다" in io.text()
    assert rig.client.calls == []  # manager down
    meta = _setup_json(paths)["claude_token"]
    assert meta == {"added_at": NOW, "issued_at": _local_day("2026-03-02")}
    assert load_state(paths)["claude_token"] == "done"
    # later steps rewrite setup.json; the token time stays (the manager reads it at start)
    save_state(paths, {**load_state(paths), "agy_login": "done"})
    assert _setup_json(paths)["claude_token"] == meta


def test_token_step_enter_is_today(paths):
    rig = Rig(paths)
    rig.clock.t = NOW
    guide, _ = rig.guide(["", "", "q"])
    assert guide.run() is False
    assert _setup_json(paths)["claude_token"] == {"added_at": NOW, "issued_at": NOW}


def test_token_step_tells_a_running_manager_the_issue_date(paths):
    rig = Rig(paths, up=True)
    rig.clock.t = NOW
    guide, _ = rig.guide(["", "2026-03-02", "q"])
    assert guide.run() is False
    want = validate_args(
        Op.CRED_ADD, {"kind": "claude-setup-token", "issued_at": int(_local_day("2026-03-02"))}
    )
    assert ("cred_add", want) in rig.client.calls
    assert "claude_token" not in _setup_json(paths)  # the manager has it


def _token_age_view():
    notice = NoticeView(
        key="token_age",
        kind="token_age",
        level="info",
        text_ko="Claude 토큰 발급일을 모릅니다",
        op="cred_add",
    )
    return make_view(decisions=(), notices=(notice,))


def test_home_token_age_todo_writes_the_date_alone(paths):
    w = World(paths, _token_age_view())
    w.clock.t = NOW
    screen, term = w.screen([b"1", b"1", paste("2026-03-02"), ENTER, ENTER, b"q"])
    run_screen(screen, term)
    want = {"kind": "claude-setup-token", "only": "issued_at", "issued_at": int(_local_day("2026-03-02"))}
    assert w.actions() == [("cred_add", validate_args(Op.CRED_ADD, want))]
    assert "발급일을 적었습니다" in screen.message


def test_home_token_age_todo_enter_is_today_and_bad_dates_are_refused(paths):
    w = World(paths, _token_age_view())
    w.clock.t = NOW
    screen, term = w.screen([b"1", b"1", ENTER, ENTER, b"1", b"1", paste("2027-12-01"), ENTER, b"q"])
    run_screen(screen, term)
    today = _local_day(time.strftime("%Y-%m-%d", time.localtime(NOW)))  # the default shown
    want = {"kind": "claude-setup-token", "only": "issued_at", "issued_at": int(today)}
    assert w.actions() == [("cred_add", validate_args(Op.CRED_ADD, want))]
    assert "날짜를 읽지 못했습니다" in screen.message  # the future date sent nothing


def test_home_token_age_todo_can_put_a_new_token_in(paths):
    from orch.creds import keychain_add_argv

    seen: list = []
    w = World(paths, _token_age_view())
    screen, term = w.screen([b"1", b"2", b"q"], run_attached=lambda argv: seen.append(list(argv)) or 0)
    run_screen(screen, term)
    assert seen == [keychain_add_argv("claude-setup-token")]
    assert w.actions() == [("cred_add", validate_args(Op.CRED_ADD, {"kind": "claude-setup-token"}))]


# --------------------------------------------------------------------------- DN-27 CLI step


def _at_cli_step(paths) -> None:
    control_init(paths)
    save_state(paths, {s: "done" for s in setup.STEPS[: setup.STEPS.index("cli")]})


def test_cli_step_comes_before_resident():
    assert setup.STEPS.index("control_files") < setup.STEPS.index("cli") < setup.STEPS.index("resident")


def test_cli_step_shows_pinned_versions_and_goes_on(paths):
    _at_cli_step(paths)
    rig = Rig(paths)
    seen: list[str] = []
    deps = rig.deps()
    deps.check_cli = lambda h: seen.append(h) or CliCheck(h, "ok", "1.2.3", f"{h} 1.2.3 고정")
    io = FakeIO(["q"])  # quits at the resident question
    assert SetupGuide(paths, io, deps).run() is False
    assert seen == ["claude", "agy"]
    assert "claude 1.2.3 고정" in io.text() and "agy 1.2.3 고정" in io.text()
    assert load_state(paths)["cli"] == "done"


def test_cli_step_out_of_range_warns_with_the_tested_range_and_goes_on(paths):
    _at_cli_step(paths)
    rig = Rig(paths)
    answers = iter(
        [
            CliCheck("claude", "warn", "9.9.9", "claude: 쓸 수 있는 고정 버전이 없음 (version_untested)"),
            CliCheck("agy", "ok", "1.5.24", "agy 1.5.24"),
            CliCheck("claude", "warn", "9.9.9", "claude: 쓸 수 있는 고정 버전이 없음 (version_untested)"),
            CliCheck("agy", "ok", "1.5.24", "agy 1.5.24"),
        ]
    )
    deps = rig.deps()
    deps.check_cli = lambda h: next(answers)
    io = FakeIO(["r", "", "q"])  # check again, then go on (warn only), quit at resident
    assert SetupGuide(paths, io, deps).run() is False
    text = io.text()
    assert CAPABILITIES["claude"].tested_versions in text and "공식 설치 안내" in text
    assert "경고만 합니다" in text
    assert load_state(paths)["cli"] == "done"


def test_cli_step_without_a_check_is_skipped_without_a_question(paths):
    _at_cli_step(paths)
    io = FakeIO(["q"])
    assert SetupGuide(paths, io, Rig(paths).deps()).run() is False
    assert load_state(paths)["cli"] == "skipped"


def test_check_cli_version_runs_nothing_when_the_cli_is_not_on_path(paths, tmp_path):
    empty = tmp_path / "empty-bin"
    empty.mkdir()

    def refuse(argv, **kw):
        raise AssertionError(f"ran {argv!r}")

    res = check_cli_version(paths, "claude", run=refuse, env_path=str(empty))
    assert res.state == "warn" and res.harness == "claude" and "claude" in res.message_ko


def test_check_cli_version_failure_is_a_warning_not_a_crash(paths, tmp_path, monkeypatch):
    from orch import cliver

    def boom(self, cap, **kw):
        raise OSError("disk")

    monkeypatch.setattr(cliver.CliVersions, "ensure_pinned", boom)
    res = check_cli_version(paths, "agy", run=lambda *a, **k: None, env_path=str(tmp_path))
    assert res.state == "warn" and "OSError" in res.message_ko


def test_home_cli_refused_todo_checks_again(paths):
    view = make_view(
        decisions=(),
        cli_refused=(CliRefusedView("claude", "9.9.9", "2.1.336", "--help에서 플래그 2개가 빠짐"),),
    )
    w = World(paths, view)
    checked: list[str] = []
    results = iter(
        [
            CliCheck("claude", "warn", "9.9.9", "claude: 쓸 수 있는 고정 버전이 없음"),
            CliCheck("claude", "ok", "2.1.337", "claude 2.1.337 고정"),
        ]
    )

    def check(h):
        checked.append(h)
        return next(results)

    screen, term = w.screen([b"1", b"1", b"x", b"1", b"1", b"q"], check_cli=check)
    run_screen(screen, term)
    assert checked == ["claude", "claude"]
    assert CAPABILITIES["claude"].tested_versions in term.text()
    assert "claude 2.1.337 고정" in screen.message and w.actions() == []


# --------------------------------------------------------------------------- DN-28 launchd


def test_context_launchd_loaded_asks_launchctl_only_when_turned_on(paths):
    run = Launchctl(print_rc=113)
    ctx = make_ctx(paths, launchd_run=run)
    assert ctx.launchd_loaded(paths) is None and run.argvs == []  # tests never run launchctl
    ctx.check_launchd = True
    assert ctx.launchd_loaded(paths) is False
    assert [a[1] for a in run.argvs] == ["print", "print"]
    run.print_rc = 0
    assert ctx.launchd_loaded(paths) is True


def test_install_removes_this_installs_agents_under_an_old_prefix(paths, tmp_path):
    agents = tmp_path / "la"
    old = launchd.install(
        paths,
        python=PY,
        run=Launchctl(),
        agents_dir=agents,
        environ=ENV,
        uid=501,
        label_prefix="local.old-mac",
    )
    assert old.ok
    # another install's plist under a third prefix: not this state root, never touched
    other = agents / "io.github.someone.agent-orchestrator.manager.plist"
    other.write_bytes(plistlib.dumps({"Label": other.stem, "WorkingDirectory": str(tmp_path / "other")}))
    (tmp_path / "other").mkdir()

    run = Launchctl()
    rep = launchd.install(
        paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501, label_prefix="io.github.octo"
    )
    assert rep.ok
    assert sorted(p.name for p in rep.removed) == [
        "local.old-mac.agent-orchestrator.manager.plist",
        "local.old-mac.agent-orchestrator.watchdog.plist",
    ]
    assert [a for a in run.argvs if a[0] == launchd.LAUNCHCTL][:2] == [
        [launchd.LAUNCHCTL, "bootout", "gui/501/local.old-mac.agent-orchestrator.manager"],
        [launchd.LAUNCHCTL, "bootout", "gui/501/local.old-mac.agent-orchestrator.watchdog"],
    ]
    assert sorted(p.name for p in agents.glob("*.plist")) == [
        "io.github.octo.agent-orchestrator.manager.plist",
        "io.github.octo.agent-orchestrator.watchdog.plist",
        "io.github.someone.agent-orchestrator.manager.plist",
    ]
    assert not any("someone" in " ".join(a) for a in run.argvs)


def test_setup_file_keeps_the_launchd_answer_and_names(paths):
    _store_prefix(paths, "io.github.octo")
    assert not launchd_declined(paths)
    set_launchd_declined(paths, True)
    save_state(paths, {"init": "done"})
    assert launchd_declined(paths) and owner_names.load_label_prefix(paths) == "io.github.octo"
    set_launchd_declined(paths, False)
    assert not launchd_declined(paths) and load_state(paths) == {"init": "done"}


def _launchd_world(paths, loaded: bool | None):
    w = World(paths, make_view(decisions=()))
    calls: list[int] = []

    def check():
        calls.append(1)
        return loaded

    return w, calls, check


def test_home_launchd_todo_appears_and_is_cached(paths):
    _store_prefix(paths, "io.github.octo")
    w, calls, check = _launchd_world(paths, False)
    screen, term = w.screen([b"q"], launchd_check=check)
    screen.refresh()
    screen.refresh()
    assert screen.view is not None and screen.view.launchd_missing
    assert len(calls) == 1  # kept for LAUNCHD_CHECK_S
    w.clock.t += 61
    screen.refresh()
    assert len(calls) == 2
    run_screen(screen, term)
    assert "launchd" in term.text()


@pytest.mark.parametrize("loaded", [True, None])
def test_home_shows_no_launchd_todo_when_loaded_or_unknown(paths, loaded):
    w, _, check = _launchd_world(paths, loaded)
    screen, _ = w.screen([], launchd_check=check)
    screen.refresh()
    assert screen.view is not None and not screen.view.launchd_missing


def test_home_launchd_todo_decline_stops_asking(paths):
    _store_prefix(paths, "io.github.octo")
    w, calls, check = _launchd_world(paths, False)
    screen, term = w.screen([b"1", b"2", b"q"], launchd_check=check)
    run_screen(screen, term)
    assert launchd_declined(paths)
    screen.refresh()
    assert screen.view is not None and not screen.view.launchd_missing


def test_home_launchd_todo_registers_with_the_stored_prefix(paths):
    _store_prefix(paths, "io.github.octo")
    control_init(paths)
    save_state(paths, {"init": "done", "resident": "skipped"})
    w, _, check = _launchd_world(paths, False)
    installed: list = []

    def install(pp, *, label_prefix):
        installed.append((pp, label_prefix))
        return launchd.InstallReport(plists=(), commands=())

    screen, term = w.screen([b"1", b"1", b"q"], launchd_check=check, install_launchd=install)
    run_screen(screen, term)
    assert installed == [(paths, "io.github.octo")]
    assert "io.github.octo.agent-orchestrator.manager" in term.text()
    assert load_state(paths)["resident"] == "done" and "등록했습니다" in screen.message


def test_home_launchd_todo_without_stored_names_offers_no_install(paths):
    w, _, check = _launchd_world(paths, False)
    installed: list = []
    screen, term = w.screen(
        [b"1", b"1", ESC, b"q"], launchd_check=check, install_launchd=lambda *a, **k: installed.append(a)
    )
    run_screen(screen, term)
    assert installed == [] and "설정 안내의 상주 단계" in term.text()


def test_settings_remove_launchd_agents_after_enter(paths, tmp_path):
    _store_prefix(paths, "io.github.octo")
    removed: list = []
    w = World(paths)
    screen, term = w.screen([b"o", b"4", ENTER, b"q"], uninstall_launchd=lambda pp: removed.append(pp))
    run_screen(screen, term)
    assert removed == [paths] and launchd_declined(paths)
    assert "상주 작업을 지웠습니다" in screen.message


def test_settings_remove_launchd_agents_cancelled(paths):
    removed: list = []
    w = World(paths)
    screen, term = w.screen([b"o", b"4", ESC, b"q"], uninstall_launchd=lambda pp: removed.append(pp))
    run_screen(screen, term)
    assert removed == [] and not launchd_declined(paths)


def test_settings_has_no_remove_item_without_launchd(paths):
    w = World(paths)
    screen, term = w.screen([b"o", ESC, b"q"])
    run_screen(screen, term)
    assert "상주 작업 지우기" not in term.text()


def test_context_uninstall_launchd_uses_the_fake_launchctl(paths, tmp_path):
    _store_prefix(paths, "io.github.octo")
    run = Launchctl()
    ctx = make_ctx(paths, launchd_run=run, agents_dir=tmp_path / "la")
    ctx.uninstall_launchd(paths)
    assert [a[1] for a in run.argvs] == ["bootout", "bootout"]
    assert all("io.github.octo" in a[2] for a in run.argvs)
