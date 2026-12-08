"""orch.control: control file validation, snapshots, and `orch init`."""

from __future__ import annotations

import os
import stat
import tomllib
from pathlib import Path

import pytest

from orch.control import schema, snapshot
from orch.control.init import TEMPLATE_FILES, init, template_text
from orch.control.schema import ControlError, load_control, parse_control
from orch.envbuild import MANAGER_GITCONFIG
from orch.model import RoleName
from orch.paths import Paths
from orch.store import repo as r
from orch.store.db import SCHEMA_VERSION, open_db

AGY_FILLED = 'model = "gemini-test-model"'


def templates(*, fill_agy: bool = True) -> dict[str, str]:
    files = {name: template_text(name) for name in TEMPLATE_FILES}
    if fill_agy:
        files["aliases.toml"] = files["aliases.toml"].replace('model = ""', AGY_FILLED)
    return files


def errors_of(files: dict[str, str]) -> tuple[str, ...]:
    with pytest.raises(ControlError) as exc:
        parse_control(files)
    return exc.value.errors


def with_file(name: str, text: str, **kw) -> dict[str, str]:
    files = templates(**kw)
    files[name] = text
    return files


def append(name: str, text: str) -> dict[str, str]:
    files = templates()
    files[name] = files[name] + "\n" + text + "\n"
    return files


def one_error(files: dict[str, str], *needles: str) -> str:
    errs = errors_of(files)
    hits = [e for e in errs if all(n in e for n in needles)]
    assert hits, errs
    return hits[0]


ROUTES_MIN = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }]
[roles.chore]
offerings = [ OFFERING ]
"""


def routes_with(entry: str) -> dict[str, str]:
    return with_file("routes.toml", ROUTES_MIN.replace("OFFERING", entry))


# ---------------------------------------------------------------------------
# templates


def test_templates_ship_as_package_data():
    for name in TEMPLATE_FILES:
        assert template_text(name).strip()
    for name in schema.TOML_FILES:
        tomllib.loads(template_text(name))


def test_templates_fail_only_on_the_empty_agy_model():
    errs = errors_of(templates(fill_agy=False))
    assert len(errs) == 1, errs
    msg = errs[0]
    assert msg.startswith("aliases.toml harness.agy.default.model: 비어 있습니다")
    assert "Gemini 모델 이름" in msg
    for role in ("plan", "test", "build", "verify", "chore"):
        assert f"roles.{role}.offerings" in msg


def test_templates_load_once_filled():
    cfg = parse_control(templates())
    assert set(cfg.routes) == set(RoleName)
    build = cfg.routes[RoleName.BUILD]
    assert [o.id for o in build] == ["claude.claude_plan.default.high", "agy.google_plan.default.high"]
    assert build[0].model == "opus" and build[0].model_vendor == "anthropic"
    assert build[0].limit_owner == "anthropic:subscription"
    assert build[1].model == "gemini-test-model" and build[1].model_vendor == "google"
    assert build[1].limit_owner == "google:subscription"
    verify = cfg.routes[RoleName.VERIFY]
    assert verify[0].harness == "agy" and verify[1].model == "sonnet"
    assert cfg.policy == schema.Policy()  # template = §19.2 defaults
    assert cfg.hosts["mac"].enabled and not cfg.hosts["docker_local"].enabled
    assert cfg.hosts["docker_local"].r2_image
    assert cfg.commander_routes == {}
    assert cfg.rubric_version().startswith("default@")
    ids = [o.id for o in cfg.offerings()]
    assert len(ids) == len(set(ids))


def test_templates_have_no_real_addresses_and_no_concurrency_keys():
    hosts = template_text("hosts.toml")
    assert "orch-mgr@vm.example" in hosts
    for name in schema.TOML_FILES:
        errs: list[str] = []
        schema._ban_walk(name, tomllib.loads(template_text(name)), "", errs)
        assert errs == []


def test_rubric_avoids_zero_findings_wording():
    text = template_text("rubrics/default.md")
    assert "0건" not in text and "정상" not in text
    assert "빠짐없이" in text  # recall oriented (§8.3)


# ---------------------------------------------------------------------------
# global rules


@pytest.mark.parametrize(
    ("name", "text", "path"),
    [
        ("policy.toml", "[quota]\nmax_workers = 4", "quota.max_workers"),
        ("policy.toml", "concurrency = 2", "concurrency"),
        ("hosts.toml", '[hosts.vm2]\nkind = "ssh_vm"\nssh_target = "u@h"\nSlots = 3', "hosts.vm2.Slots"),
        (
            "aliases.toml",
            '[harness.claude.fast]\nmodel = "x"\nvendor = "anthropic"\nparallel = 2',
            "parallel",
        ),
        (
            "routes.toml",
            "[roles.command]\noffering_slots = 2\nofferings = []",
            "roles.command.offering_slots",
        ),
        ("policy.toml", "[ui]\nmaxParallel = 2", "ui.maxParallel"),
        ("policy.toml", "[memory]\nMAX_CONCURRENT = 2", "memory.MAX_CONCURRENT"),
        ("policy.toml", "[merge_queue]\nparallelism = 2", "merge_queue.parallelism"),
        ("policy.toml", "[placement]\nWorkers = 2", "placement.Workers"),
    ],
)
def test_concurrency_keys_are_refused_anywhere(name, text, path):
    # policy.toml: the whole file is replaced (missing keys default); others get a new table.
    errs = errors_of(with_file(name, text) if name == "policy.toml" else append(name, text))
    banned = [e for e in errs if "동시 실행 개수" in e]
    assert banned and banned[0].startswith(f"{name} ") and path in banned[0], errs
    key = path.rsplit(".", 1)[-1]
    assert not any("모르는 키" in e and e.split(":")[0].endswith(key) for e in errs), errs


def test_concurrency_key_inside_an_offering_table():
    errs = errors_of(
        routes_with('{ harness = "claude", route = "claude_plan", model = "default", max_concurrent = 2 }')
    )
    assert any("roles.chore.offerings[0].max_concurrent" in e and "동시 실행 개수" in e for e in errs)


def test_is_concurrency_key():
    for key in ("max_workers", "Concurrency", "worker_slots", "maxConcurrent", "max-parallel", "WORKERS"):
        assert schema.is_concurrency_key(key), key
    for key in ("agy_worker_users", "enabled", "memory_gib_hint", "backpressure_threshold_min"):
        assert not schema.is_concurrency_key(key), key


def test_toml_syntax_error_names_file():
    msg = one_error(with_file("hosts.toml", "[hosts.mac\nkind = 1"), "hosts.toml: TOML 문법 오류")
    assert "line" in msg


@pytest.mark.parametrize("name", schema.TOML_FILES)
def test_broken_file_gives_one_error_not_follow_up_noise(name):
    errs = errors_of(with_file(name, "this is = = not toml"))
    assert errs == tuple(e for e in errs if e.startswith(f"{name}: TOML 문법 오류")) and len(errs) == 1


def test_missing_files():
    files = templates()
    del files["policy.toml"]
    del files["rubrics/default.md"]
    errs = errors_of(files)
    assert any(e.startswith("policy.toml: 파일이 없습니다") for e in errs)
    assert any(e.startswith("rubrics/default.md: 파일이 없습니다") for e in errs)


def test_secret_in_control_file_is_refused_without_echoing_it():
    token = "sk-ant-oat01-" + "Ab3d" * 10
    files = templates()
    files["rubrics/default.md"] += f"\n예시 {token}\n"
    msg = one_error(files, "rubrics/default.md", "비밀값")
    assert token not in msg and "anthropic_oauth_token" in msg


def test_all_errors_are_reported_together():
    files = templates()
    files["policy.toml"] = '[memory]\nmode = "fast"\n[quota]\nhuman_reserve_pct = 80\n'
    files["hosts.toml"] = '[hosts.x]\nkind = "pc"\n'
    errs = errors_of(files)
    assert len(errs) >= 3
    assert any("memory.mode" in e for e in errs)
    assert any("quota.human_reserve_pct" in e for e in errs)
    assert any("hosts.x.kind" in e for e in errs)


# ---------------------------------------------------------------------------
# policy.toml


@pytest.mark.parametrize(
    ("text", "needles"),
    [
        ('[memory]\nmode = "fast"', ("policy.toml memory.mode", '"max" 또는 "normal"')),
        ("[memory]\nmode = 1", ("policy.toml memory.mode", "문자열")),
        ("[quota]\nhuman_reserve_pct = 51", ("quota.human_reserve_pct", "0~50")),
        ("[quota]\nhuman_reserve_pct = -1", ("quota.human_reserve_pct", "0~50")),
        ("[quota]\nhuman_reserve_pct = true", ("quota.human_reserve_pct", "정수")),
        ("[quota]\nhuman_reserve_pct = 10.5", ("quota.human_reserve_pct", "정수")),
        ('[quota]\naimd_enabled = "yes"', ("quota.aimd_enabled", "참/거짓")),
        ("[quota]\nhuman_reserve = 1", ("quota.human_reserve", "모르는 키")),
        ("[merge_queue]\nbackpressure_threshold_min = 0", ("backpressure_threshold_min", "1 이상")),
        ("[placement]\ntransfer_time_to_gib_per_min = 0", ("transfer_time_to_gib_per_min", "0보다 커야")),
        ('[commander]\nsoft_guard_mode = "block"', ("commander.soft_guard_mode", '"warn" 또는 "reject"')),
        ("[alerts]\ncost_usd_thresholds = [50, 20]", ("alerts.cost_usd_thresholds", "순서")),
        ("[alerts]\ncost_usd_thresholds = [0, 20]", ("alerts.cost_usd_thresholds", "0보다 큰")),
        ("[alerts]\ncost_usd_thresholds = 20", ("alerts.cost_usd_thresholds", "목록")),
        (
            '[alerts]\nwebhook_url_keychain_ref = "https://hooks.example/x"',
            ("webhook_url_keychain_ref", "키체인"),
        ),
        ("[remote_control]\nenabled = 1", ("remote_control.enabled", "참/거짓")),
        ("[telemetry]\nenabled = true", ("policy.toml telemetry", "모르는 키")),
        ('memory = "max"', ("policy.toml [memory]", "표")),
        ("[agy]\nlogin_homes = 0", ("agy.login_homes", "1~8")),
        ("[agy]\nlogin_homes = 9", ("agy.login_homes", "1~8")),
        ('[agy]\nlogin_homes = "2"', ("agy.login_homes", "정수")),
        ("[agy]\nhomes = 2", ("agy.homes", "모르는 키")),
    ],
)
def test_policy_validation(text, needles):
    one_error(with_file("policy.toml", text), *needles)


def test_policy_missing_keys_take_defaults():
    cfg = parse_control(
        with_file("policy.toml", '[memory]\nmode = "normal"\n[quota]\nhuman_reserve_pct = 50\n')
    )
    assert cfg.policy.memory.mode == "normal"
    assert cfg.policy.quota.human_reserve_pct == 50 and cfg.policy.quota.aimd_enabled
    assert cfg.policy.alerts.cost_usd_thresholds == (20.0, 50.0, 100.0)
    cfg = parse_control(with_file("policy.toml", "[placement]\ntransfer_time_to_gib_per_min = 1\n"))
    assert cfg.policy.placement.transfer_time_to_gib_per_min == 1.0


def test_policy_agy_login_homes_default_and_value():
    """Owner decision 2026-12-07: the number of agy login homes, P1a-DEFAULT 1."""
    assert (
        parse_control(with_file("policy.toml", "")).policy.agy.login_homes
        == schema.AGY_LOGIN_HOMES_DEFAULT
        == 1
    )
    cfg = parse_control(with_file("policy.toml", "[agy]\nlogin_homes = 3\n"))
    assert cfg.policy.agy.login_homes == 3


# ---------------------------------------------------------------------------
# routes.toml


def test_codex_is_off():
    msg = one_error(routes_with('{ harness = "codex", route = "openai_api", model = "default" }'), "codex")
    assert "꺼 둠: 사용자 결정, 키 등록 뒤 켬" in msg and "roles.chore.offerings[0].harness" in msg


@pytest.mark.parametrize(
    ("harness", "route"), [("claude", "anthropic_api"), ("agy", "gemini_api"), ("claude", "openai_api")]
)
def test_api_routes_wait_for_p3(harness, route):
    entry = f'{{ harness = "{harness}", route = "{route}", model = "default", effort = "high" }}'
    msg = one_error(routes_with(entry), "roles.chore.offerings[0].route")
    assert "P3" in msg and route in msg


@pytest.mark.parametrize(
    ("entry", "needles"),
    [
        (
            '{ harness = "opencode", route = "claude_plan", model = "default" }',
            ("harness", "claude 또는 agy"),
        ),
        ('{ harness = "claude", route = "google_plan", model = "default" }', ("route", "agy 하네스로만")),
        ('{ harness = "claude", route = "team_plan", model = "default" }', ("route", "모르는 경로")),
        ('{ harness = "claude", route = "claude_plan", model = "default", effort = "turbo" }', ("effort",)),
        ('{ harness = "claude", route = "claude_plan", model = "def.ault" }', ("model", "별칭 이름")),
        ('{ harness = "claude", route = "claude_plan" }', ("offerings[0].model", "빠졌습니다")),
        (
            '{ harness = "claude", route = "claude_plan", model = "default", tier = "x" }',
            ("tier", "모르는 키"),
        ),
        ('{ harness = "claude", route = "claude_plan", model = 3 }', ("offerings[0].model", "문자열")),
        ('"claude.claude_plan.default.high"', ("roles.chore.offerings[0]", "표")),
        (
            '{ harness = "claude", route = "claude_plan", model = "fast" }',
            ("[harness.claude.fast]", "없습니다"),
        ),
    ],
)
def test_route_entry_validation(entry, needles):
    one_error(routes_with(entry), *needles)


def test_duplicate_offering_in_a_role():
    e = '{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }'
    one_error(routes_with(f"{e}, {e}"), "roles.chore.offerings[1]", "두 번")


def test_roles_must_exist_and_be_non_empty():
    text = ROUTES_MIN.replace("OFFERING", "").replace("[roles.plan]\n", "[roles.planning]\n")
    errs = errors_of(with_file("routes.toml", text))
    assert any("roles.planning" in e and "모르는 키" in e for e in errs)
    assert any(e.startswith("routes.toml roles.plan: 빠졌습니다") for e in errs)
    assert any("roles.chore.offerings: 비어 있습니다" in e for e in errs)


def test_commander_roles_are_accepted():
    text = ROUTES_MIN.replace(
        "OFFERING", '{ harness = "claude", route = "claude_plan", model = "default", effort = "low" }'
    )
    text += (
        '[roles.command]\nofferings = [{ harness = "claude", route = "claude_plan", model = "default" }]\n'
    )
    cfg = parse_control(with_file("routes.toml", text))
    assert [o.id for o in cfg.commander_routes["command"]] == ["claude.claude_plan.default.none"]
    assert "claude.claude_plan.default.none" in [o.id for o in cfg.offerings()]


# ---------------------------------------------------------------------------
# aliases.toml


@pytest.mark.parametrize(
    ("text", "needles"),
    [
        ('[harness.claude.default]\nmodel = "opus"\nvendor = "google"', ("harness.claude.default.vendor",)),
        ('[harness.gemini.default]\nmodel = "x"\nvendor = "google"', ("harness.gemini", "claude 또는 agy")),
        ('[harness.codex.default]\nmodel = "x"\nvendor = "openai"', ("harness.codex", "꺼 둠")),
        ('[harness.claude.default]\nvendor = "anthropic"', ("harness.claude.default.model", "빠졌습니다")),
        ('[harness.claude.default]\nmodel = "--dangerous"\nvendor = "anthropic"', ("default.model", "'-'")),
        ('[harness.claude.default]\nmodel = "opus"\nvendor = "anthropic"\nnote = 1', ("note", "모르는 키")),
        ('[harness.claude."a.b"]\nmodel = "opus"\nvendor = "anthropic"', ("별칭 이름",)),
        ("[models]\nx = 1", ("aliases.toml models", "모르는 키")),
    ],
)
def test_alias_validation(text, needles):
    files = templates()
    files["aliases.toml"] = text
    one_error(files, *needles)


def test_agy_may_call_claude_models():
    files = templates()
    files["aliases.toml"] += '\n[harness.agy.claude_via_agy]\nmodel = "claude-x"\nvendor = "anthropic"\n'
    cfg = parse_control(files)
    assert cfg.aliases["agy"]["claude_via_agy"].vendor == "anthropic"


# ---------------------------------------------------------------------------
# hosts.toml


@pytest.mark.parametrize(
    ("text", "needles"),
    [
        ('[hosts.x]\nkind = "pc"', ("hosts.x.kind", "mac, docker_local")),
        ("[hosts.x]\nenabled = true", ("hosts.x.kind", "빠졌습니다")),
        ('[hosts.d]\nkind = "docker_local"', ("hosts.d.r2_image", "빠졌습니다")),
        ('[hosts.d]\nkind = "docker_local"\nr2_image = "-it"', ("hosts.d.r2_image", "이미지")),
        ('[hosts.v]\nkind = "docker_remote"\nr2_image = "img"', ("hosts.v.ssh_target", "빠졌습니다")),
        ('[hosts.v]\nkind = "ssh_vm"\nssh_target = "-oProxyCommand=x"', ("hosts.v.ssh_target", "'-'")),
        ('[hosts.v]\nkind = "ssh_vm"\nssh_target = "u@h"\nusd_per_hour = -1', ("usd_per_hour", "0 이상")),
        (
            '[hosts.v]\nkind = "ssh_vm"\nssh_target = "u@h"\nagy_worker_users = ["Bad User"]',
            ("agy_worker_users",),
        ),
        ('[hosts.v]\nkind = "ssh_vm"\nssh_target = "u@h"\nparent = "nowhere"', ("hosts.v.parent",)),
        ('[hosts.m2]\nkind = "mac"\nssh_target = "u@h"', ("hosts.m2.ssh_target", "모르는 키")),
        ('[hosts.m2]\nkind = "mac"\nmemory_gib_hint = 0', ("hosts.m2.memory_gib_hint", "0보다")),
        ('[hosts.mac]\nkind = "mac"\n[hosts.mac2]\nkind = "mac"', ('"mac" 장소는 하나만',)),
        ('[hosts."a.b"]\nkind = "mac"', ("장소 이름",)),
        ('[hosts.mac]\nkind = "mac"\nenabled = "yes"', ("hosts.mac.enabled", "참/거짓")),
    ],
)
def test_host_validation(text, needles):
    one_error(with_file("hosts.toml", text), *needles)


def test_remote_host_example_and_enabled_defaults():
    text = template_text("hosts.toml")
    text += (
        '\n[hosts.vm1]\nkind = "docker_remote"\nenabled = true\nssh_target = "orch-mgr@vm.example"\n'
        'r2_image = "orch-r2:local"\nprovider = ""\nusd_per_hour = 0.05\nspot = false\nmanaged = false\n'
        'parent = ""\nagy_worker_users = ["agy-w1", "agy-w2"]\n'
        '\n[hosts.vm2]\nkind = "ssh_vm"\nssh_target = "vm2"\nparent = "mac"\n'
    )
    cfg = parse_control(with_file("hosts.toml", text))
    vm1, vm2 = cfg.hosts["vm1"], cfg.hosts["vm2"]
    assert vm1.enabled and vm1.ssh_target == "orch-mgr@vm.example" and vm1.usd_per_hour == 0.05
    assert vm1.parent is None and vm1.provider is None and vm1.agy_worker_users == ("agy-w1", "agy-w2")
    assert not vm2.enabled  # non-mac hosts are off unless enabled = true
    assert vm2.parent == "mac"


# ---------------------------------------------------------------------------
# snapshot: bundle, hash, diff, prepare_apply


@pytest.fixture
def control_dir(tmp_path) -> Path:
    d = tmp_path / "control"
    (d / "rubrics").mkdir(parents=True, mode=0o700)
    os.chmod(d, 0o700)
    for name, text in templates().items():
        p = d / name
        p.write_text(text, encoding="utf-8")
        os.chmod(p, 0o600)
    return d


def test_read_bundle_lists_and_ignores(control_dir):
    (control_dir / "commander.toml").write_text("x = 1")
    (control_dir / "notes").mkdir()
    (control_dir / "rubrics" / "draft.txt").write_text("x")
    (control_dir / "rubrics" / "short.md").write_text("짧은 루브릭")
    # Explicit mode: with umask 002 (Ubuntu's default) a new file is group-writable and refused.
    os.chmod(control_dir / "rubrics" / "short.md", 0o644)
    b = snapshot.read_bundle(control_dir)
    assert b.errors == ()
    assert list(b.files) == sorted(b.files)
    assert set(b.files) == {*schema.TOML_FILES, "rubrics/default.md", "rubrics/short.md"}
    assert b.ignored == ("commander.toml", "notes/", "rubrics/draft.txt")
    cfg = load_control(control_dir)
    assert set(cfg.rubrics) == {"default", "short"}


def test_symlinks_are_refused(control_dir, tmp_path):
    outside = tmp_path / "elsewhere.toml"
    outside.write_text(template_text("hosts.toml"))
    (control_dir / "hosts.toml").unlink()
    (control_dir / "hosts.toml").symlink_to(outside)
    b = snapshot.read_bundle(control_dir)
    assert any(e.startswith("hosts.toml: 심볼릭 링크") for e in b.errors)
    assert "hosts.toml" not in b.files
    with pytest.raises(ControlError):
        load_control(control_dir)

    (control_dir / "hosts.toml").unlink()
    (control_dir / "hosts.toml").write_text(template_text("hosts.toml"))
    (control_dir / "rubrics" / "linked.md").symlink_to(outside)
    assert any("rubrics/linked.md: 심볼릭 링크" in e for e in snapshot.read_bundle(control_dir).errors)

    link_dir = tmp_path / "control-link"
    link_dir.symlink_to(control_dir)
    assert any("심볼릭 링크" in e for e in snapshot.read_bundle(link_dir).errors)


def test_writable_by_others_is_reported_not_fixed(control_dir):
    p = control_dir / "routes.toml"
    os.chmod(p, 0o664)
    b = snapshot.read_bundle(control_dir)
    assert any(e.startswith("routes.toml: 그룹이나 다른 사용자가 쓸 수 있습니다") for e in b.errors)
    assert stat.S_IMODE(os.stat(p).st_mode) == 0o664
    os.chmod(p, 0o600)
    os.chmod(control_dir / "rubrics", 0o777)
    assert any(e.startswith("rubrics: 그룹이나") for e in snapshot.read_bundle(control_dir).errors)


def test_other_owner_is_reported(control_dir, monkeypatch):
    real = os.getuid()
    monkeypatch.setattr(snapshot.os, "getuid", lambda: real + 1)
    b = snapshot.read_bundle(control_dir)
    assert any("다른 사용자 소유" in e for e in b.errors)


def test_non_regular_and_non_utf8_files(control_dir):
    (control_dir / "aliases.toml").unlink()
    os.mkfifo(control_dir / "aliases.toml")
    (control_dir / "rubrics" / "bin.md").write_bytes(b"\xff\xfe\x00")
    os.chmod(control_dir / "rubrics" / "bin.md", 0o644)  # umask 002 would add a mode error
    b = snapshot.read_bundle(control_dir)
    assert any(e.startswith("aliases.toml: 일반 파일이 아닙니다") for e in b.errors)
    assert any(e.startswith("rubrics/bin.md: UTF-8") for e in b.errors)


def test_bundle_hash_is_stable_and_sensitive():
    files = templates()
    h = snapshot.bundle_hash(files)
    assert h == snapshot.bundle_hash(dict(reversed(list(files.items()))))
    assert len(h) == 64
    changed = dict(files)
    changed["policy.toml"] += " "
    assert snapshot.bundle_hash(changed) != h
    renamed = dict(files)
    renamed["rubrics/other.md"] = renamed.pop("rubrics/default.md")
    assert snapshot.bundle_hash(renamed) != h


def test_diff():
    a = {"policy.toml": "a = 1\nb = 2\n", "rubrics/old.md": "old"}
    b = {"policy.toml": "a = 1\nb = 3\n", "rubrics/new.md": "new\n"}
    out = snapshot.diff(a, b)
    assert "--- applied/policy.toml" in out and "+++ current/policy.toml" in out
    assert "-b = 2\n" in out and "+b = 3\n" in out
    assert "--- applied/rubrics/old.md\n+++ /dev/null" in out
    assert "--- /dev/null\n+++ current/rubrics/new.md" in out
    assert snapshot.diff(b, b) == ""
    assert "+++ current/policy.toml" in snapshot.diff(None, b)


def test_prepare_apply_and_record(control_dir, tmp_path):
    plan = snapshot.prepare_apply(control_dir, None)
    assert plan.changed and plan.hash == snapshot.bundle_hash(plan.files)
    assert "+++ current/routes.toml" in plan.diff_text
    conn = open_db(tmp_path / "orch.db")
    from orch.store.db import migrate

    migrate(conn)
    r.insert_policy_snapshot(conn, plan.hash, plan.files)
    r.upsert_offerings(conn, plan.config.offerings())
    last = r.latest_policy_snapshot(conn)

    again = snapshot.prepare_apply(control_dir, last)
    assert not again.changed and again.diff_text == "" and again.hash == last.hash

    routes = control_dir / "routes.toml"
    routes.write_text(routes.read_text().replace('effort = "medium"', 'effort = "low"'))
    edited = snapshot.prepare_apply(control_dir, last)
    assert edited.changed and '+  { harness = "claude"' in edited.diff_text

    # An invalid edit is refused with every problem, before anything is recorded.
    routes.write_text(routes.read_text() + "\nmax_workers = 8\n")
    (control_dir / "policy.toml").write_text('[memory]\nmode = "huge"\n')
    with pytest.raises(ControlError) as exc:
        snapshot.prepare_apply(control_dir, last)
    assert len(exc.value.errors) == 2
    assert r.latest_policy_snapshot(conn).hash == last.hash
    conn.close()


def test_templates_pass_the_apply_checks():
    assert schema.apply_problems(parse_control(templates())) == []


def test_same_model_aliases_with_different_vendors_are_refused_at_apply_dn04(control_dir):
    # A mislabeled agy alias for the build's Claude model would judge it as cross_vendor.
    aliases = control_dir / "aliases.toml"
    aliases.write_text(
        aliases.read_text() + '\n[harness.agy.opus_via_agy]\nmodel = "claude-opus-9"\nvendor = "google"\n'
    )
    files = snapshot.read_bundle(control_dir).files
    parse_control(files)  # the schema alone accepts it: an older applied snapshot still loads
    with pytest.raises(ControlError) as exc:
        snapshot.prepare_apply(control_dir, None)
    (err,) = exc.value.errors
    assert "harness.claude.default / harness.agy.opus_via_agy" in err and "vendor" in err
    # Named with the vendor that made it, the alias is fine (agy may call Claude models).
    aliases.write_text(
        aliases.read_text().replace(
            '"claude-opus-9"\nvendor = "google"', '"claude-opus-9"\nvendor = "anthropic"'
        )
    )
    assert snapshot.prepare_apply(control_dir, None).changed


def test_a_worker_offering_without_a_verifier_of_another_model_is_refused_dn24(control_dir):
    routes = control_dir / "routes.toml"
    # verify on opus only: the build and test offerings on opus have no other-model judge.
    routes.write_text(
        ROUTES_MIN.replace(
            '[roles.verify]\nofferings = [{ harness = "claude", route = "claude_plan", model = "alt_tier"',
            '[roles.verify]\nofferings = [{ harness = "claude", route = "claude_plan", model = "default"',
        ).replace(
            "OFFERING", '{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }'
        )
    )
    with pytest.raises(ControlError) as exc:
        snapshot.prepare_apply(control_dir, None)
    roles = sorted(e.split(":", 1)[0] for e in exc.value.errors)
    assert roles == ["routes.toml roles.build", "routes.toml roles.test"]  # plan is not judged here
    assert all("claude.claude_plan.default.high(opus)" in e and "결정 3" in e for e in exc.value.errors)
    # Any verify offering of another model is enough.
    agy = '{ harness = "agy", route = "google_plan", model = "default", effort = "high" }'
    end = 'model = "default", effort = "high" }'
    routes.write_text(routes.read_text().replace(f"{end}]\n[roles.chore]", f"{end}, {agy}]\n[roles.chore]"))
    assert snapshot.prepare_apply(control_dir, None).changed


# ---------------------------------------------------------------------------
# init


def tree_modes(paths: Paths) -> dict[Path, int]:
    out = {}
    for root in (paths.config_root, paths.state_root):
        for dirpath, _, filenames in os.walk(root):
            for p in [Path(dirpath), *(Path(dirpath) / f for f in filenames)]:
                out[p] = stat.S_IMODE(os.lstat(p).st_mode)
    return out


def test_init_creates_private_tree(tmp_path):
    paths = Paths(tmp_path / "cfg", tmp_path / "state")
    rep = init(paths)
    assert set(rep.created_dirs) == set(paths.private_dirs())
    assert rep.loose_dirs == () and rep.kept_files == ()
    assert rep.schema_version == SCHEMA_VERSION
    for d in paths.private_dirs():
        assert stat.S_IMODE(os.stat(d).st_mode) == 0o700, d
    for name in TEMPLATE_FILES:
        p = paths.control / name
        assert p.read_text(encoding="utf-8") == template_text(name)
        assert stat.S_IMODE(os.stat(p).st_mode) == 0o600, p
    assert paths.git_config.read_text() == MANAGER_GITCONFIG
    assert stat.S_IMODE(os.stat(paths.git_config).st_mode) == 0o600
    assert stat.S_IMODE(os.stat(paths.db).st_mode) == 0o600
    assert set(rep.written_files) == {
        *(paths.control / n for n in TEMPLATE_FILES),
        paths.git_config,
        paths.db,
    }
    conn = open_db(paths.db, readonly=True)
    assert conn.execute("PRAGMA user_version").fetchone()[0] == SCHEMA_VERSION
    conn.close()
    # The fresh control dir passes the file rules; only the agy model is left to fill.
    with pytest.raises(ControlError) as exc:
        load_control(paths.control)
    assert len(exc.value.errors) == 1 and "harness.agy.default.model" in exc.value.errors[0]


def test_init_is_idempotent_and_never_overwrites(tmp_path):
    paths = Paths(tmp_path / "cfg", tmp_path / "state")
    init(paths)
    routes = paths.control / "routes.toml"
    routes.write_text("# my own routes\n")
    os.chmod(routes, 0o640)
    before = tree_modes(paths)
    rep = init(paths)
    assert rep.created_dirs == () and rep.written_files == ()
    assert len(rep.kept_files) == len(TEMPLATE_FILES) + 2
    assert routes.read_text() == "# my own routes\n"
    assert tree_modes(paths) == before


def test_init_tightens_loose_private_dirs(tmp_path):
    """DN-37: an existing private dir open to group or others goes back to 0700."""
    paths = Paths(tmp_path / "cfg", tmp_path / "state")
    paths.config_root.mkdir()
    os.chmod(paths.config_root, 0o755)
    rep = init(paths)
    assert rep.loose_dirs == (paths.config_root,) == rep.tightened_dirs
    assert stat.S_IMODE(os.stat(paths.config_root).st_mode) == 0o700
    assert paths.config_root not in rep.created_dirs


def test_init_reports_a_loose_dir_it_cannot_own(tmp_path):
    """A symlink in place of a private dir is reported, never chmod-ed through."""
    paths = Paths(tmp_path / "cfg", tmp_path / "state")
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir()
    os.chmod(elsewhere, 0o755)
    paths.config_root.mkdir(mode=0o700)
    paths.control.symlink_to(elsewhere, target_is_directory=True)
    tightened, refused = paths.tighten_private_dirs()
    assert tightened == [] and refused == [paths.control]
    assert stat.S_IMODE(os.stat(elsewhere).st_mode) == 0o755


def test_init_does_not_follow_a_planted_symlink(tmp_path):
    paths = Paths(tmp_path / "cfg", tmp_path / "state")
    paths.control.mkdir(parents=True)
    target = tmp_path / "victim.txt"
    target.write_text("keep")
    (paths.control / "policy.toml").symlink_to(target)
    rep = init(paths)
    assert target.read_text() == "keep"
    assert paths.control / "policy.toml" in rep.kept_files
