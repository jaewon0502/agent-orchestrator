"""The public docs agree with the code on the rules a person must follow, and carry no
owner-specific values (DESIGN §19.4 item 1: names are detected at setup and kept in
local state only).

Only facts that are already settled in code are checked here: card runners and the
full-test command (§3.1, §9.1), the fixed ``main`` branch, the agy commander deny
list (§16.8), section references and the synthetic Claude fixture ids. The owner
decisions of 2026-12-06 add: the setup guide's step order (§18.1), the agent-app
terminal limits and refusal events (§2.1), the CLI follow-up (§4.7), the agy login
check (§6.3), the watchdog time (§19.4) and the manual Linux checks (§14 P1c). For the
Rust version: where git is started, the shedding order (§17.5), CLI sandboxes and Docker
scoring (§17.1), read from the Rust sources as text.
"""

from __future__ import annotations

import ipaddress
import json
import re
from pathlib import Path

import pytest

from orch import cards, cliver
from orch import protected as prot
from orch.adapters import agy
from orch.cli import setup
from orch.dev import checks
from orch.human import protocol, server
from orch.manager import core, repos, watch

REPO = Path(__file__).resolve().parents[1]
DESIGN = REPO / "DESIGN.md"
USAGE = REPO / "USAGE.md"
PROVISION = REPO / "scripts" / "provision-remote-vm.sh"
PUBLIC_DOCS = (
    DESIGN,
    USAGE,
    REPO / "README.md",
    REPO / "nano-scope.md",
    REPO / "scripts" / "README.md",
    REPO / "tests" / "fixtures" / "claude" / "SOURCES.md",
)
CLAUDE_FIXTURES = REPO / "tests" / "fixtures" / "claude"
README = REPO / "README.md"
VERIFY = REPO / "verify.sh"
CRATES = REPO / "crates"
ENGINE_SRC = CRATES / "orch-engine" / "src"
PORTING = CRATES / "orch-engine" / "PORTING.md"

#: Well-known addresses and ranges the design names (metadata, resolver, loopback,
#: private and CGNAT ranges for egress rules). Anything else may be someone's host.
ALLOWED_IPV4 = frozenset(
    {
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "127.0.0.1",
        "127.0.0.53",
        "169.254.0.0/16",
        "169.254.169.254",
        "172.16.0.0/12",
        "192.168.0.0/16",
    }
)
DOC_NETS = tuple(ipaddress.ip_network(n) for n in ("192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"))
_IPV4 = re.compile(r"(?<![\d.])\d{1,3}(?:\.\d{1,3}){3}(?:/\d{1,2})?(?![\d.])")
_HOME_PATH = re.compile(r"/(?:Users|home)/[A-Za-z0-9_.-]+")
_SECTION_REF = re.compile(r"§(\d+(?:\.\d+)?)")
_PLACEHOLDER_ID = "00000000-0000-4000-8000-"


def _text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def _usage_card_rules() -> str:
    """The '카드를 쓸 때 지킬 것 (P1a)' list: from its heading to the next blank line."""
    text = _text(USAGE)
    start = text.index("**카드를 쓸 때 지킬 것 (P1a).**")
    end = text.find("\n\n", start)
    return text[start : end if end != -1 else len(text)]


def _design_section(heading_prefix: str) -> str:
    text = _text(DESIGN)
    start = text.index(heading_prefix)
    nxt = re.compile(r"^#{2,3} ", re.M).search(text, start + len(heading_prefix))
    return text[start : nxt.start() if nxt else len(text)]


def _design_section_ids() -> set[str]:
    ids: set[str] = set()
    for line in _text(DESIGN).splitlines():
        if m := re.match(r"^## (\d+)\.", line):
            ids.add(m.group(1))
        elif m := re.match(r"^### (\d+\.\d+)\b", line):
            ids.add(m.group(1))
    # §1 is a numbered list of facts, cited as §1.N.
    facts = _design_section("## 1. ")
    ids.update(f"1.{n}" for n in re.findall(r"^(\d+)\. ", facts, re.M))
    return ids


# ------------------------------------------------------------------ card rules


def test_usage_card_rules_name_every_runner_and_prefix() -> None:
    rules = _usage_card_rules()
    for runner, prefixes in cards.RUNNER_PREFIXES.items():
        assert f"`{runner}`" in rules, runner
        for prefix in prefixes:
            assert " ".join(prefix) in rules, prefix


@pytest.mark.parametrize("wrapper", ["uv run", "poetry run", "pnpm", "yarn"])
def test_usage_card_rules_name_refused_wrappers(wrapper: str) -> None:
    assert f"`{wrapper}`" in _usage_card_rules()


def test_usage_card_rules_state_full_test_and_branch() -> None:
    rules = _usage_card_rules()
    assert f"`{' '.join(repos.DEFAULT_FULL_TEST.argv)}`" in rules
    assert f"`{repos.MAIN_BRANCH}` 브랜치" in rules


def test_usage_card_rules_state_skip_and_test_only_rules() -> None:
    rules = _usage_card_rules()
    assert "plan·chore 카드뿐" in rules  # skipped > 0 (cards: only plan and chore)
    assert "테스트 파일만 가리키는 `owns_paths`" in rules
    assert "build 카드는 테스트 파일을 더하거나 고치거나 지울 수 없습니다" in rules


def test_design_protected_list_names_the_decision_records() -> None:
    """DN-36: §9.3 lists the decision records, which only plan cards change (§10)."""
    section = _design_section("### 9.3 ")
    for glob in (*prot.DECISION_GLOBS, *prot.CONTRACT_GLOBS):
        assert prot.is_protected(glob.replace("**", "x.md")) is not None, glob
    assert all(f"`{g}`" in section for g in prot.DECISION_GLOBS)
    assert "plan 카드만" in section


# ------------------------------------------------------------- agy commander


def test_design_commander_section_names_the_adapter_deny_list() -> None:
    section = _design_section("### 16.8 ")
    for rule in agy.LOCKDOWN_DENY:
        tool = rule.split("(", 1)[0]
        assert f"`{tool}`" in section, tool
    assert "agy-commander-lock" in section


# ------------------------------------------------- owner decisions 2026-12-06

#: The words each setup step goes by in DESIGN §18.1 '처음 실행', in setup.STEPS order.
_SETUP_STEP_WORDS = {
    "init": "`orch init`",
    "claude_token": "setup-token",
    "agy_login": "agy 로그인 확인",
    "control_files": "제어 파일 확인",
    "cli": "CLI 버전 확인",
    "resident": "관리 프로그램 상주",
    "policy": "제어 파일 반영",
}


def _hours(seconds: float) -> str:
    assert seconds % 3600 == 0, seconds
    return f"{int(seconds // 3600)}시간마다"


def _minutes(seconds: float) -> str:
    assert seconds % 60 == 0, seconds
    return f"{int(seconds // 60)}분마다"


def test_design_first_run_lists_the_setup_steps_in_code_order() -> None:
    assert tuple(_SETUP_STEP_WORDS) == setup.STEPS  # a new or moved step needs the doc too
    text = _text(DESIGN)
    start = text.index("**처음 실행: 설정 안내 (P1a)**")
    block = text[start : text.index("**홈 화면", start)]
    items = re.findall(r"^  \d+\. (.+)$", block, re.M)
    assert len(items) == len(setup.STEPS), items
    for step, item in zip(setup.STEPS, items, strict=True):
        assert _SETUP_STEP_WORDS[step] in item, (step, item)


def test_usage_first_run_names_the_steps_in_code_order() -> None:
    text = _text(USAGE)
    para = text[text.index("**맥 설정 (P1a부터).**") :]
    para = para[: para.index("\n\n")]
    words = (
        "setup-token 붙여 넣기",
        "agy 로그인 확인",
        "제어 파일 채우기",
        "`agy` 버전 확인",
        "`launchd` 상주",
        "제어 파일 반영",
    )
    assert len(words) == len(setup.STEPS) - 1  # `orch init` is "디렉터리를 만든 뒤"
    at = [para.index(w) for w in words]
    assert at == sorted(at), dict(zip(words, at, strict=True))


def test_docs_name_the_agent_app_terminal_ops_and_refusal_events() -> None:
    section = _design_section("### 2.1 ")
    for op in protocol.STOP_ONLY_OPS:
        assert f"`orch {op.value}`" in section, op
    assert "peer_refused" in section
    interval = server.REFUSAL_EVENT_INTERVAL_S
    assert f"{int(interval)}초에 한 번" in section
    assert interval % 60 == 0 and f"{int(interval // 60)}분에 한 번" in _text(USAGE)


def test_docs_state_the_cli_follow_up_schedule_and_probation() -> None:
    section = _design_section("### 4.7 ")
    usage = _text(USAGE)
    for doc in (section, usage):
        assert _hours(core.CLI_FOLLOW_EVERY_S) in doc
        assert f"처음 끝난 시도 {cliver.PROBATION_ATTEMPTS}개" in doc
    for argv in cliver.EXTRA_HELP[agy.HARNESS]:
        assert f"`{argv[0]}`" in section, argv
    assert "auto_promoted" in section and "PATH의 CLI" in section


def test_docs_state_the_agy_login_check_schedule() -> None:
    section = _design_section("### 6.3 ")
    usage = _text(USAGE)
    for doc in (section, usage):
        assert _hours(core.AGY_LOGIN_EVERY_S) in doc
        assert _minutes(core.AGY_LOGIN_RECHECK_S) in doc
    assert f"`{core.AGY_LOGIN_OFF_KO}`" in section


def _tested_range_words(spec: str) -> str:
    """Turn ">=1.5.24,<=1.5.25" into "1.5.24~1.5.25" and "==1.5.24" into "1.5.24"."""
    parts = [p.strip().lstrip("<>=") for p in spec.split(",")]
    return "~".join(parts)


def test_usage_names_the_tested_cli_versions_of_the_code() -> None:
    """The first manager start needs a tested version (§4.7): USAGE names the ranges the
    adapters hold, so a widened or narrowed range cannot leave the install note stale."""
    from orch.adapters import claude

    usage = _text(USAGE)
    assert f"`claude` {_tested_range_words(claude.CAPABILITY.tested_versions)}" in usage
    assert f"`agy` {_tested_range_words(agy.TESTED_VERSIONS)}" in usage


def test_design_judge_lock_names_the_agy_r0_launch_the_code_builds() -> None:
    """§8.2: the agy judge runs without --mode, Default through --settings (§7.2); --mode
    plan is refused by precheck (no effect with --disable-slash-commands, 1.5.25)."""
    from orch.adapters.base import Role

    section = _design_section("### 8.2 ")
    assert agy.ROLE_MODE[Role.R0] is None and agy.MODE_PLAN not in agy.ALLOWED_MODES
    assert "agy `--mode plan`(" not in section
    assert '`agentMode: ""`' in section and f"`toolPermission: {agy.REVIEW_TOOL_PERMISSION}`" in section
    assert "`mode_not_allowed`" in section


def test_docs_state_the_watchdog_time() -> None:
    stale = f"{int(watch.STALE_S)}초"
    assert stale in _design_section("### 19.4 ")
    assert stale in _text(USAGE)


_MANUAL_LINUX = sorted(i for i in checks.MANUAL_STEPS if i.startswith("manual-linux-"))


def _readme_section(heading: str) -> str:
    """From the line that is exactly ``heading`` to the next ``## `` heading."""
    text = _text(README)
    start = text.index(f"\n{heading}\n") + 1
    nxt = re.compile(r"^## ", re.M).search(text, start + len(heading))
    return text[start : nxt.start() if nxt else len(text)]


def test_readme_says_codex_is_off_in_the_python_reference() -> None:
    """The control schema refuses the codex harness (§4.1), so a credential does not turn it
    on in the Python reference; the Rust build binds it on the ChatGPT subscription route."""
    from orch.control import schema

    assert "codex" in schema.OFF_HARNESSES and "codex" not in schema.HARNESSES
    rows = [line for line in _text(README).splitlines() if line.startswith("| OpenAI | Codex |")]
    assert len(rows) == 1
    row = rows[0]
    assert "활성화 가능" not in row
    assert "Python 참조판" in row and "쓸 수 없음" in row
    workers = _text(REPO / "crates" / "orch" / "src" / "workers.rs")
    assert '("codex", "codex_chatgpt", "openai", "openai:subscription")' in workers
    assert "`codex_chatgpt`" in row


def test_readme_names_the_rust_toolchain_verify_needs() -> None:
    """verify.sh stops without cargo and runs the Rust workspace checks before pytest."""
    verify = _text(VERIFY)
    assert "if ! command -v cargo >/dev/null; then" in verify
    assert "cargo test --workspace --locked" in verify
    section = _readme_section("## 검증")
    assert "Rust 도구 체인" in section and "`cargo`" in section
    assert "rust-toolchain.toml" in section and "Python 3.12" in section


def _rust_code(path: Path) -> str:
    """The file up to its ``mod tests``."""
    return re.split(r"^#\[cfg\(test\)\]\nmod tests\b", _text(path), maxsplit=1, flags=re.M)[0]


def _engine_files() -> list[Path]:
    return [p for p in sorted(ENGINE_SRC.rglob("*.rs")) if p.name != "tests.rs"]


def _line_with(path: Path, marker: str) -> str:
    lines = [line for line in _text(path).splitlines() if marker in line]
    assert len(lines) == 1, marker
    return lines[0]


def test_porting_names_every_engine_file_that_starts_git_itself() -> None:
    """O5 says where git calls are counted or replaced: ``Git::run`` and ``Git::stream``. A
    file that starts git past them has to be named there, or its calls are missed."""
    own = [p for p in _engine_files() if 'Command::new("git")' in _rust_code(p)]
    rule = _line_with(PORTING, "**O5. ")
    assert [str(p) for p in own if f"`{p.relative_to(ENGINE_SRC)}`" not in rule] == []


def test_porting_says_whether_single_blob_reads_still_start_git_each() -> None:
    """O5 names the move of ``cat-file -s`` into ``--batch`` as a reduction still to do."""
    single = '"cat-file", "-s"' in _rust_code(ENGINE_SRC / "gitops" / "canonical.rs")
    today = _line_with(PORTING, "지금 판(`gitops/canonical.rs`)")
    assert ("`cat-file -s`" in today) is single


def test_readme_does_not_promise_a_shedding_order_the_manager_lacks() -> None:
    """While the manager gives every worker the same priority and progress, memory shedding
    stops the one started last (§17.5)."""
    resident = _rust_code(ENGINE_SRC / "manager" / "resident.rs")
    if "priority: 0," in resident and "recent_progress: 0.0," in resident:
        readme = _text(README)
        assert "우선순위가 낮고" not in readme
        assert "가장 늦게 시작한 작업자부터" in readme


def test_readme_names_every_cli_started_with_its_own_sandbox() -> None:
    rule = _line_with(README, "- **보안 격리 없음**")
    launches = sorted(CRATES.glob("orch-adapter-*/src/launch.rs"))
    assert launches
    for launch in launches:
        if '"--sandbox"' in _rust_code(launch):
            assert f"`{launch.parents[1].name.removeprefix('orch-adapter-')}`" in rule


def test_docs_call_docker_scoring_a_plan_until_the_engine_has_it() -> None:
    """Contest scoring in Docker (§17.1): no engine code acts on ``MetricScoring::Docker``."""
    if any("MetricScoring::Docker" in _rust_code(p) for p in _engine_files()):
        return
    for doc in (README, USAGE):
        said = [s for s in re.split(r"(?<=다)\. |\n", _text(doc)) if "대회용 채점" in s]
        assert said, doc.name
        assert [s for s in said if "계획" not in s] == [], doc.name


def test_there_are_manual_linux_checks() -> None:
    assert len(_MANUAL_LINUX) >= 4


@pytest.mark.parametrize("check_id", _MANUAL_LINUX)
def test_manual_linux_checks_are_p1c_entry_checks_for_an_optional_host(check_id: str) -> None:
    """Owner decision 1: remote hosts are optional and the Linux checks are P1c entry
    checks (§14 P1c '시작 전 확인'); the provision script names each of them."""
    title, source, instructions = checks.MANUAL_STEPS[check_id]
    assert "원격 Linux 호스트(있을 때만)" in title
    assert "§14 P1c" in source
    assert "declared deviation" not in instructions and "원격 VM" not in title + instructions
    header = []
    for line in _text(PROVISION).splitlines()[1:]:
        if not line.startswith("#"):
            break
        header.append(line)
    assert check_id in "\n".join(header)


def test_check_sources_resolve() -> None:
    known = _design_section_ids()
    for check in checks.REGISTRY:
        missing = sorted({r for r in _SECTION_REF.findall(check.source) if r not in known})
        assert not missing, (check.id, missing)


# -------------------------------------------------------------- section refs


@pytest.mark.parametrize("doc", [p for p in PUBLIC_DOCS if p != DESIGN], ids=lambda p: p.name)
def test_section_references_resolve(doc: Path) -> None:
    known = _design_section_ids()
    missing = sorted({ref for ref in _SECTION_REF.findall(_text(doc)) if ref not in known})
    assert not missing, f"{doc.name} cites sections DESIGN.md does not have: {missing}"


# ------------------------------------------------------- no owner-specific data


@pytest.mark.parametrize("doc", PUBLIC_DOCS, ids=lambda p: p.name)
def test_public_docs_hold_no_home_paths_or_host_addresses(doc: Path) -> None:
    text = _text(doc)
    assert not _HOME_PATH.findall(text)
    for found in _IPV4.findall(text):
        if found in ALLOWED_IPV4:
            continue
        net = ipaddress.ip_network(found, strict=False)
        assert any(net.subnet_of(d) for d in DOC_NETS), f"{doc.name}: {found}"


@pytest.mark.parametrize("doc", PUBLIC_DOCS, ids=lambda p: p.name)
def test_public_docs_hold_no_concrete_github_names(doc: Path) -> None:
    text = _text(doc)
    assert not re.findall(r"[A-Za-z0-9][A-Za-z0-9-]*@users\.noreply\.github\.com", text)
    assert not re.findall(r"\bio\.github\.[A-Za-z0-9]", text)


def test_claude_synthetic_fixture_ids_are_placeholders() -> None:
    files = sorted(CLAUDE_FIXTURES.glob("synthetic_*.jsonl"))
    assert files
    for path in files:
        for line in _text(path).splitlines():
            if not line.strip():
                continue
            obj = json.loads(line)
            for key in ("session_id", "uuid", "user_message_uuid"):
                value = obj.get(key)
                if value is not None:
                    assert value.startswith(_PLACEHOLDER_ID), (path.name, key, value)
