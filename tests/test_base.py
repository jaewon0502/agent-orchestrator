import ast
import dataclasses
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters import agy, claude
from orch.adapters.base import (
    Credential,
    Launch,
    LaunchSpec,
    Role,
    WorkerAdapter,
    flags_from_help,
    parse_version,
    version_in_range,
)
from orch.envbuild import base_worker_env, finalize

FIXTURES = Path(__file__).parent / "fixtures"
SRC = Path(__file__).resolve().parents[1] / "src" / "orch"


def test_parse_version():
    assert parse_version("2.1.336 (Claude Code)") == (2, 1, 336)
    assert parse_version("1.5.24") == (1, 5, 24)
    assert parse_version("no version") is None


@pytest.mark.parametrize(
    ("v", "spec", "ok"),
    [
        ((2, 1, 336), ">=2.1.336,<2.2", True),
        ((2, 2, 0), ">=2.1.336,<2.2", False),
        ((1, 5, 23), ">=1.5.24", False),
        ((1, 5, 24), "==1.5.24", True),
    ],
)
def test_version_in_range(v, spec, ok):
    assert version_in_range(v, spec) is ok


def test_version_in_range_rejects_bad_spec():
    with pytest.raises(ValueError):
        version_in_range((1, 0, 0), "~1.0")


# --------------------------------------------------------------------------- flags_from_help (§4.7)


def test_flags_from_help_strict_and_loose():
    text = "  --safe-mode  Use safe mode\n  -p, --print  print\n  foo-bar --x-y"
    assert flags_from_help(text) == {"--safe-mode", "-p", "--print"}
    # loose=True keeps the old behaviour: any flag-looking token anywhere.
    assert flags_from_help(text, loose=True) == {"--safe-mode", "-p", "--print", "--x-y"}


COMMANDER_STYLE = """\
Usage: tool [options] [prompt]

Use -p/--print for non-interactive output

Options:
  -p, --print                 Print and exit. Works with
                              --output-format=stream-json only
  --tools <tools...>          Built-in tools: "" for none
  --allowed-tools, --allowedTools <tools...>
      Comma list (e.g. "Bash(git *)") or see the
      default of --tools
  --cloud [id|url]            Attach (see --hidden-in-text)
                              --not-an-option) wrapped text
  -v, --version               Output the version number

Commands:
  doctor                      Check --health-flag
"""


def test_flags_from_help_strict_reads_only_the_option_column():
    strict = flags_from_help(COMMANDER_STYLE)
    assert strict == {
        "-p",
        "--print",
        "--tools",
        "--allowed-tools",
        "--allowedTools",
        "--cloud",
        "-v",
        "--version",
    }
    # Mentioned in descriptions, usage text or command help only: never counted strictly.
    loose = flags_from_help(COMMANDER_STYLE, loose=True)
    assert {"--output-format", "--hidden-in-text", "--not-an-option", "--health-flag"} <= loose - strict


def test_flags_from_help_go_and_gnu_styles():
    # Go flag style: one flag per line, description on the next line after a tab.
    go = "Usage of x:\n  --mode string\n    \t--not-a-flag description\n  --sandbox\n    \tRun sandboxed\n"
    assert flags_from_help(go) == {"--mode", "--sandbox"}
    assert "--not-a-flag" in flags_from_help(go, loose=True)
    # GNU style: long-only options indented further than short ones.
    gnu = (
        "  -a, --all                  do not ignore entries starting with .\n"
        "      --author               with -l, print the author\n"
        "                             --block-size=SIZE in the text\n"
    )
    assert flags_from_help(gnu) == {"-a", "--all", "--author"}
    # No inline descriptions at all (detect tests use this shape).
    assert flags_from_help("  -p, --print\n  --output-format\n") == {"-p", "--print", "--output-format"}
    assert flags_from_help("") == frozenset()


@pytest.mark.parametrize("capture", ["recorded_help_2.1.336.txt", "recorded_help_2.1.337.txt"])
def test_flags_from_help_recorded_claude_capture(capture):
    text = (FIXTURES / "claude" / capture).read_text()
    strict = flags_from_help(text)
    assert set(claude.REQUIRED_FLAGS) <= strict, set(claude.REQUIRED_FLAGS) - strict
    assert {"-p", "--print", "--disallowedTools", "--disallowed-tools", "--bare"} <= strict
    # Only in the description of --permission-prompts and of the respawn command.
    assert "--permission-prompt-tool" not in strict
    assert "--all" not in strict
    assert {"--permission-prompt-tool", "--all"} <= flags_from_help(text, loose=True)
    assert "--max-turns" not in flags_from_help(text, loose=True)  # not in the help at all


def test_flags_from_help_recorded_agy_capture():
    # agy prints help on stderr, one flag per line (Go-like); detect reads stdout+stderr.
    text = (FIXTURES / "agy" / "help_1.5.24.txt").read_text()
    strict = flags_from_help(text)
    assert set(agy.CAPABILITY.required_flags) <= strict, set(agy.CAPABILITY.required_flags) - strict
    assert strict == flags_from_help(text, loose=True)  # agy help mentions no extra flags


# --------------------------------------------------------------------------- shared contracts


def test_contract_defaults():
    launch = Launch(argv=("/bin/true",), env={}, cwd=Path("/"))
    assert launch.role is None
    fields = {f.name: f for f in dataclasses.fields(LaunchSpec)}
    assert fields["allow_google_ai_credits"].default is False


def _spec(tmp_path: Path, harness: str) -> LaunchSpec:
    cred = (
        Credential(kind="claude_oauth_token", value="test-token-not-real")
        if harness == "claude"
        else Credential(kind="agy_os_login")
    )
    return LaunchSpec(
        role=Role.R1,
        exe=f"/orch-test/bin/{harness}",
        workdir=tmp_path / "work",
        home=tmp_path / "home",
        state_dir=tmp_path / "state",
        tmpdir=tmp_path / "tmp",
        git_config_global=tmp_path / "gitconfig",
        model="model-x",
        credential=cred,
        stream_input=True,
        source_env={"PATH": "/usr/bin:/bin"},
    )


ADAPTERS = [
    pytest.param(lambda: claude.ClaudeAdapter(protected_dirs=()), "claude", id="claude"),
    pytest.param(lambda: agy.AgyAdapter(login_home=Path("/orch-test/agy-homes/1")), "agy", id="agy"),
]


@pytest.mark.parametrize(("make", "harness"), ADAPTERS)
def test_adapters_set_launch_role(tmp_path, make, harness):
    a: WorkerAdapter = make()
    assert a.build_launch(_spec(tmp_path, harness)).role is Role.R1


@pytest.mark.parametrize(("make", "harness"), ADAPTERS)
@pytest.mark.parametrize("text", ["one line", "two\nlines\r\n", "", "끝에 줄바꿈\n"])
def test_encode_user_message_is_one_line_without_newline(make, harness, text):
    """WorkerAdapter contract: ONE line, no trailing newline; send_line adds it."""
    line = make().encode_user_message(text)
    assert line and "\n" not in line and "\r" not in line
    assert line == line.strip()


# --------------------------------------------------------------------------- problem codes


def _constants() -> dict[str, str]:
    return {k: v for k, v in vars(pc).items() if k.isupper() and isinstance(v, str)}


def test_problem_code_values_are_unique_and_grouped():
    consts = _constants()
    assert len(set(consts.values())) == len(consts), "two constants share a value"
    assert set(consts.values()) == pc.ALL
    assert pc.ALL == pc.PRECHECK | pc.INIT_CHECK | pc.PROC | pc.DETECT | pc.JUDGE | pc.ATTEMPT
    groups = [pc.PRECHECK, pc.INIT_CHECK, pc.PROC, pc.DETECT, pc.JUDGE, pc.ATTEMPT]
    assert sum(len(g) for g in groups) == len(pc.ALL), "a code sits in two groups"
    assert pc.HARNESS_DRIFT <= pc.ALL and pc.INIT_CHECK <= pc.HARNESS_DRIFT


def _problem_code_args(path: Path) -> list[tuple[int, ast.expr]]:
    tree = ast.parse(path.read_text(), filename=str(path))
    out = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Call) and getattr(node.func, "id", None) == "Problem":
            out += [(node.lineno, kw.value) for kw in node.keywords if kw.arg == "code"]
    return out


def test_every_emitted_problem_code_is_a_constant():
    """Every Problem(code=...) in src/orch names an orch.problem_codes constant (pc.NAME)."""
    consts = _constants()
    seen = 0
    for path in sorted(SRC.rglob("*.py")):
        if path.name == "problem_codes.py":
            continue
        for line, value in _problem_code_args(path):
            seen += 1
            where = f"{path.relative_to(SRC)}:{line}"
            assert isinstance(value, ast.Attribute) and getattr(value.value, "id", None) == "pc", where
            assert value.attr in consts, f"{where}: pc.{value.attr} is not defined"
    assert seen > 50  # claude, agy, proc and detect all emit codes


def test_base_env_is_allowlisted(tmp_path: Path):
    src = {"PATH": "/bin", "LANG": "C", "SSH_AUTH_SOCK": "/s", "ANTHROPIC_API_KEY": "k", "HOME": "/Users/x"}
    env = finalize(
        base_worker_env(
            source_env=src, home=tmp_path / "h", tmpdir=tmp_path / "t", git_config_global=tmp_path / "g"
        )
    )
    assert env["HOME"] == str(tmp_path / "h")
    assert env["GIT_CONFIG_NOSYSTEM"] == "1"
    assert env["GIT_TERMINAL_PROMPT"] == "0"
    assert "SSH_AUTH_SOCK" not in env
    assert "ANTHROPIC_API_KEY" not in env
