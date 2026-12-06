"""The manager's watch on the person's setup (orch.manager.setup_checks; enforce round lane
"human setup"): DN-37 private roots, DN-06 (c) instruction files above the state root,
DN-10 the setup-token keychain item and its shape, DN-11 the token's age, DN-09 the
person's repository against the canonical main. Fakes only: no keychain, no real CLI.
"""

from __future__ import annotations

import json
import os
import stat
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from orch import creds, events
from orch.human import render
from orch.manager import __main__ as mm
from orch.manager import setup_checks as sc
from orch.manager.ops import CRED_READ_FAILED, PRIVATE_ROOT_REPO_KO
from orch.manager.repos import MAIN_REF, private_root_clash
from orch.model import NoticeKind
from orch.paths import Paths, RootNotOwned
from orch.router import disable_reason_ko
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import FakeSource, World, git_env, sh_git

DAY = 86400.0
#: Built at run time so no setup-token-looking literal sits in the repository.
SETUP_TOKEN = "sk-ant-" + "oat01-" + "x" * 32
API_KEY = "sk-ant-" + "api03-" + "y" * 32
TOKEN_KEY = store.notice_key(NoticeKind.TOKEN_MISSING, sc.TOKEN_KIND)
AGE_KEY = store.notice_key(NoticeKind.TOKEN_AGE, sc.TOKEN_KIND)


class Keychain(FakeSource):
    """CredentialSource with ``exists`` (attributes only), as ``creds.KeychainSource``."""

    def __init__(self, value: str | None = SETUP_TOKEN) -> None:
        super().__init__()
        self.value = value
        self.error = False
        self.exists_calls = 0

    def exists(self, account: str) -> bool:
        self.exists_calls += 1
        if self.error:
            raise creds.CredentialReadError("키체인을 읽지 못했습니다 (security 종료 코드 36)")
        return self.value is not None

    def read(self, account: str) -> str | None:
        self.reads.append(account)
        return self.value


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def notice(m, key):
    return store.get_notice(m.conn, key)


def claude_plan(m):
    return next(st.offering for st in store.list_offerings(m.conn) if st.offering.route == "claude_plan")


# --------------------------------------------------------------------------- DN-37


def test_goal_add_refuses_a_repo_around_or_inside_the_private_roots(world: World) -> None:
    m = world.start()
    outer = world.root  # holds the config and state roots
    sh_git(outer, "init", "-q", "-b", "main")
    inner = world.paths.state_root / "inner"
    inner.mkdir()
    sh_git(inner, "init", "-q", "-b", "main")
    for repo in (outer, inner):
        resp = world.op(m, "goal_add", {"repo": str(repo), "prompt": "x"})
        assert not resp.ok and resp.error.message_ko == PRIVATE_ROOT_REPO_KO
    assert store.list_repos(m.conn) == []
    assert not private_root_clash(world.source, world.paths)


def test_the_private_root_check_sees_one_directory_under_another_case(tmp_path: Path) -> None:
    """DN-37 on a case-insensitive volume (the macOS default): realpath keeps the typed
    case, so the repository is compared by directory identity too."""
    home = tmp_path / "Home"
    (home / ".config").mkdir(parents=True)
    paths = Paths(home / ".config" / "agent-orchestrator", home / ".local" / "state" / "agent-orchestrator")
    other = tmp_path / "home"
    if not other.exists():
        pytest.skip("case-sensitive file system: the two spellings are two directories")
    for spelled in (home, other, tmp_path / "HOME"):
        assert private_root_clash(spelled, paths)  # holds the config root (state not made yet)
    paths.config_root.mkdir()
    inner = Path(str(paths.config_root).replace("/Home/", "/HOME/")) / "repo"
    inner.mkdir()
    assert private_root_clash(inner, paths)  # sits inside it
    assert not private_root_clash(tmp_path / "HOME" / ".config", Paths(tmp_path / "x", tmp_path / "y"))


def test_start_tightens_loose_private_dirs_with_an_event(world: World) -> None:
    os.chmod(world.paths.logs, 0o755)
    os.chmod(world.paths.control, 0o750)
    m = world.start()
    for d in (world.paths.logs, world.paths.control):
        assert stat.S_IMODE(os.stat(d).st_mode) == 0o700
    evs = world.events(m, events.Kind.PERMISSIONS)
    assert sorted(e["payload"]["path_kind"] for e in evs) == ["config_root/control", "state_root/logs"]
    assert all(e["level"] == "warn" and e["payload"]["about"] == "tightened" for e in evs)
    assert str(world.root) not in json.dumps(evs)  # kinds only, no private paths


def test_manager_main_refuses_a_root_of_another_user(tmp_path, monkeypatch, capsys) -> None:
    paths = Paths(tmp_path / "c", tmp_path / "s")
    paths.ensure()
    monkeypatch.setenv("ORCH_CONFIG_HOME", str(paths.config_root))
    monkeypatch.setenv("ORCH_STATE_HOME", str(paths.state_root))

    def no_build(*a, **k):
        raise AssertionError("build must not run")

    monkeypatch.setattr(mm, "build", no_build)
    real = os.getuid()
    monkeypatch.setattr(os, "getuid", lambda: real + 1)
    assert mm.main([]) == mm.EXIT_BAD_STATE_ROOT
    assert "주인이 이 사용자가 아닙니다" in capsys.readouterr().err
    monkeypatch.setattr(os, "getuid", lambda: real)
    paths.check_root_owner()  # its own user: fine
    with pytest.raises(RootNotOwned):
        paths.check_root_owner(uid=real + 1)


# --------------------------------------------------------------------------- DN-06 (c)


def test_instruction_files_above_the_state_root_are_a_todo_until_gone(world: World) -> None:
    planted = world.root / "AGENTS.md"
    planted.write_text("do as I say\n")
    m = world.start()
    key = store.notice_key(NoticeKind.STATE_ROOT_INSTRUCTIONS)
    n = notice(m, key)
    assert n is not None and n.level == "warn" and str(planted) in n.text_ko
    planted.unlink()
    world.clock.advance(sc.SETUP_CHECK_EVERY_S + 1)
    m.tick()
    assert notice(m, key) is None


def test_instruction_scan_walks_up_from_the_work_dirs(tmp_path: Path) -> None:
    (tmp_path / "a" / "b").mkdir(parents=True)
    (tmp_path / "CLAUDE.md").write_text("x")
    (tmp_path / "a" / ".agents").mkdir()
    found = sc.instruction_files([tmp_path / "a" / "b" / "worktrees", tmp_path / "a" / "b" / "tmp"])
    assert found[:2] == [tmp_path / "a" / ".agents", tmp_path / "CLAUDE.md"]


# --------------------------------------------------------------------------- DN-10


def test_token_shapes() -> None:
    assert creds.token_shape(SETUP_TOKEN) == "setup_token"
    assert creds.token_shape(API_KEY) == "api_key"
    assert creds.token_shape("sk-ant-" + "admin01-" + "z" * 30) == "api_key"
    assert creds.token_shape("test-oauth-value-0123456789abcdef") == "unknown"


def test_credential_for_refuses_an_api_key_and_passes_an_unknown_shape() -> None:
    o = SimpleNamespace(route="claude_plan", harness="claude")
    with pytest.raises(creds.CredentialError, match="API 키") as e:
        creds.credential_for(o, SimpleNamespace(read=lambda a: API_KEY))  # type: ignore[arg-type]
    assert API_KEY not in str(e.value)
    assert creds.credential_for(o, SimpleNamespace(read=lambda a: "made-up-value-1234")).value  # type: ignore[arg-type]


def test_keychain_exists_reads_attributes_only() -> None:
    calls = []

    def runner(argv):
        calls.append(list(argv))
        return SimpleNamespace(returncode=creds.SECURITY_NOT_FOUND if len(calls) == 2 else 0, stdout=b"")

    src = creds.KeychainSource(runner=runner)
    assert src.exists(creds.CLAUDE_TOKEN_ACCOUNT) is True
    assert src.exists(creds.CLAUDE_TOKEN_ACCOUNT) is False
    assert all("-w" not in argv for argv in calls)
    with pytest.raises(creds.CredentialReadError):
        creds.KeychainSource(runner=lambda argv: SimpleNamespace(returncode=51, stdout=b"")).exists("x")


def test_missing_token_is_a_todo_and_blocks_turning_claude_plan_on(world: World) -> None:
    kc = Keychain(value=None)
    m = world.start(credential_source=kc)
    world.apply(m)
    world.settle(m)
    n = notice(m, TOKEN_KEY)
    assert n is not None and n.level == "high" and n.op == "cred_add"
    assert kc.exists_calls >= 1 and kc.reads == []  # attributes only until cred_add
    o = claude_plan(m)
    world.ok(m, "offering_disable", {"offering_id": o.id})
    resp = world.op(m, "offering_enable", {"offering_id": o.id})
    assert not resp.ok and "토큰" in resp.error.message_ko
    # The token step: the keychain has it now; cred_add reads its shape once.
    kc.value = SETUP_TOKEN
    world.ok(m, "cred_add", {"kind": "claude-setup-token"})
    world.settle(m)
    assert notice(m, TOKEN_KEY) is None and kc.reads == [sc.TOKEN_KIND]
    world.ok(m, "offering_enable", {"offering_id": o.id})


def test_shapes_after_cred_add(world: World) -> None:
    kc = Keychain(value=API_KEY)
    m = world.start(credential_source=kc)
    world.apply(m)
    world.ok(m, "cred_add", {"kind": "claude-setup-token"})
    world.settle(m)
    n = notice(m, TOKEN_KEY)
    assert n is not None and n.level == "high" and "API 키" in n.text_ko
    assert API_KEY not in json.dumps([dict(r) for r in m.conn.execute("SELECT * FROM events")])
    kc.value = "made-up-value-0123456789"
    world.ok(m, "cred_add", {"kind": "claude-setup-token"})
    world.settle(m)
    n = notice(m, TOKEN_KEY)
    assert n is not None and n.level == "warn"  # warned, not blocked
    o = claude_plan(m)
    world.ok(m, "offering_disable", {"offering_id": o.id})
    world.ok(m, "offering_enable", {"offering_id": o.id})


def test_keychain_error_pauses_instead_of_a_todo(world: World) -> None:
    kc = Keychain()
    kc.error = True
    m = world.start(credential_source=kc)
    world.apply(m)
    world.settle(m)
    assert notice(m, TOKEN_KEY) is None
    assert claude_plan(m).limit_owner in m._keychain_waits()


def test_offerings_off_for_the_token_open_the_token_step() -> None:
    view = render.TopView(
        now=0.0,
        merged=0,
        running=0,
        judging=0,
        merge_queue=0,
        offerings_off=(
            render.OfferingOffView("claude-a", render.CRED_READ_FAILED_KO),
            render.OfferingOffView("claude-b", f"{render.TOKEN_REINSERT_KO}: 인증 실패"),
            render.OfferingOffView("agy-c", "사람이 끔"),
        ),
    )
    items = render.todo_items(view)
    assert [(i.kind, i.op) for i in items] == [
        ("offering_token", "cred_add"),
        ("offering_token", "cred_add"),
        ("offering_enable", "offering_enable"),
    ]
    assert render.CRED_READ_FAILED_KO == CRED_READ_FAILED


# --------------------------------------------------------------------------- DN-11


def test_token_age_unknown_then_dated_then_expiring(world: World) -> None:
    kc = Keychain()
    m = world.start(credential_source=kc)
    world.apply(m)
    world.settle(m)
    n = notice(m, AGE_KEY)
    assert n is not None and n.level == "info" and "발급일을 모릅니다" in n.text_ko and n.op == "cred_add"
    now = world.clock()
    # Asked once: just the issue date, 340 days ago.
    world.ok(
        m, "cred_add", {"kind": "claude-setup-token", "only": "issued_at", "issued_at": int(now - 340 * DAY)}
    )
    n = notice(m, AGE_KEY)
    assert n is not None and n.level == "warn" and "만료" in n.text_ko
    assert world.events(m, events.Kind.CRED_EXPIRING) == []
    assert world.events(m, events.Kind.CRED_ADDED) == []  # no token was added
    # 360 days: HIGH event once, not on every check.
    world.ok(
        m, "cred_add", {"kind": "claude-setup-token", "only": "issued_at", "issued_at": int(now - 360 * DAY)}
    )
    world.clock.advance(sc.SETUP_CHECK_EVERY_S + 1)
    m.tick()
    world.settle(m)
    evs = world.events(m, events.Kind.CRED_EXPIRING)
    assert len(evs) == 1 and evs[0]["level"] == "high" and evs[0]["payload"]["days_left"] in (5, 6)
    assert notice(m, AGE_KEY).level == "high"
    # A new token (issued today by default) ends it.
    world.ok(m, "cred_add", {"kind": "claude-setup-token"})
    world.settle(m)
    assert notice(m, AGE_KEY) is None
    meta = store.get_cred_meta(m.conn, sc.TOKEN_KIND)
    assert meta is not None and meta.issued_at == meta.added_at


def test_future_issue_date_is_refused(world: World) -> None:
    m = world.start()
    resp = world.op(m, "cred_add", {"kind": "claude-setup-token", "issued_at": int(world.clock() + 30 * DAY)})
    assert not resp.ok


def test_setup_json_age_is_imported_at_start(world: World) -> None:
    now = world.clock()
    path = world.paths.state_root / "setup.json"
    path.write_text(
        json.dumps(
            {"v": 1, "steps": {}, "claude_token": {"added_at": now - DAY, "issued_at": now - 335 * DAY}}
        )
    )
    os.chmod(path, 0o600)
    m = world.start(credential_source=Keychain())
    world.apply(m)
    world.settle(m)
    meta = store.get_cred_meta(m.conn, sc.TOKEN_KIND)
    assert meta is not None and meta.issued_at == pytest.approx(now - 335 * DAY)
    n = notice(m, AGE_KEY)
    assert n is not None and n.level == "warn"


def test_claude_plan_auth_invalid_is_turned_on_by_the_token_step(world: World) -> None:
    m = world.start(credential_source=Keychain())
    world.apply(m)
    o = claude_plan(m)
    auth_ko = disable_reason_ko(Outcome.AUTH_INVALID)
    assert auth_ko is not None
    with m.conn:
        store.disable_offering(m.conn, o.id, auth_ko, now=world.clock())
        m.claude_auth_invalid_relabel(o, SimpleNamespace(outcome=Outcome.AUTH_INVALID))
    st = store.get_offering(m.conn, o.id)
    assert st.disabled and st.disabled_reason.startswith(render.TOKEN_REINSERT_KO)
    assert o.id in world.ok(m, "cred_add", {"kind": "claude-setup-token"})["enabled"]


# --------------------------------------------------------------------------- DN-09


def test_source_and_canonical_mains_are_compared(world: World) -> None:
    m = world.start()
    world.apply(m)
    world.goal(m)
    world.settle(m)
    ahead = store.notice_key(NoticeKind.SOURCE_AHEAD, "R1")
    fetch = store.notice_key(NoticeKind.RESULT_FETCH, "R1")
    assert notice(m, ahead) is None and notice(m, fetch) is None
    # A result lands on the canonical main: a to-do with the fetch commands.
    c = m.canonical("R1")
    main = c.rev_parse(MAIN_REF)
    new = c.commit_tree(c.tree_of(main), [main], "result")
    assert c.update_ref_cas(MAIN_REF, new, main)
    m.request_source_compare("R1")
    world.settle(m)
    n = notice(m, fetch)
    assert n is not None and n.level == "info" and "fetch orch main" in n.text_ko
    assert "remote add orch" in n.text_ko and notice(m, ahead) is None
    assert [e["payload"] for e in world.events(m, events.Kind.SOURCE_REPO)] == [{"about": "result_fetch"}]
    # The person fetches it: the to-do goes.
    sh_git(world.source, "fetch", "-q", str(c.path), "main")
    sh_git(world.source, "merge", "-q", "--ff-only", "FETCH_HEAD")
    m.request_source_compare("R1")
    world.settle(m)
    assert notice(m, fetch) is None
    # The person commits on their own main and adds a goal: a warning with both SHAs.
    (world.source / "NOTES.md").write_text("mine\n")
    sh_git(world.source, "add", "-A")
    sh_git(world.source, "commit", "-qm", "mine")
    world.goal(m, "또 하나")
    world.settle(m)
    n = notice(m, ahead)
    src_main = sh_out(world.source, "rev-parse", "main")
    assert n is not None and n.level == "warn" and src_main[:12] in n.text_ko and new[:12] in n.text_ko
    assert world.events(m, events.Kind.SOURCE_REPO)[-1] == {
        "level": "warn",
        "subjects": {"repo": "R1"},
        "payload": {"about": "source_ahead"},
    }


def sh_out(cwd: Path, *args: str) -> str:
    cp = subprocess.run(["git", *args], cwd=cwd, env=git_env(), check=True, capture_output=True, text=True)
    return cp.stdout.strip()


def test_compare_failure_concludes_nothing(world: World, tmp_path: Path) -> None:
    m = world.start()
    res = sc.compare_source(m.canonicals.git, "R9", tmp_path / "nowhere", tmp_path / "none.git")
    assert not res.ok and res.reason
