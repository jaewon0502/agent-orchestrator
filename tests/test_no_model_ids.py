"""DR-16 (DN-39): no model id in the code (DESIGN §4.1 "코드에는 모델 id가 없다").

Every string constant under ``src/orch`` is scanned with ``ast``; docstrings and comments
are left out (they may name a model as an example). Models come from aliases.toml, and the
P0 paid checks take theirs from ``orch-p0 checks run --model harness=id`` or that file.
"""

from __future__ import annotations

import ast
import io
import re
from pathlib import Path

import pytest

from orch.dev import checks as ck
from orch.dev import cli

SRC = Path(__file__).resolve().parents[1] / "src" / "orch"

#: Model id shapes of the vendors orch drives or may drive (P1a-DEFAULT, kept broad).
MODEL_ID = re.compile(
    r"(?<![A-Za-z0-9_])(?:"
    r"claude-(?:opus|sonnet|haiku|fable|instant|mythos)\b"
    r"|claude-\d"
    r"|(?:opus|sonnet|haiku)-\d"
    r"|gemini-(?:\d|pro\b|flash|ultra|nano|exp)"
    r"|gpt-(?:\d|4o)"
    r"|o[1-9]-(?:mini|pro|preview)\b"
    r")",
    re.IGNORECASE,
)
#: Strings that look like a model id but are not one (none yet; check ids such as
#: "claude-r1-init-auth" do not match the shapes above).
ALLOWED: frozenset[str] = frozenset()


def _docstrings(tree: ast.AST) -> set[int]:
    out: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
            body = node.body
            if body and isinstance(body[0], ast.Expr) and isinstance(body[0].value, ast.Constant):
                if isinstance(body[0].value.value, str):
                    out.add(id(body[0].value))
    return out


def model_ids_in(text: str) -> list[tuple[int, str]]:
    """(line, string) of every non-docstring string constant that holds a model id."""
    tree = ast.parse(text)
    skip = _docstrings(tree)
    hits: list[tuple[int, str]] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Constant) or not isinstance(node.value, str) or id(node) in skip:
            continue
        if node.value in ALLOWED:
            continue
        if MODEL_ID.search(node.value):
            hits.append((node.lineno, node.value))
    return sorted(hits)


def test_the_scan_finds_ids_and_skips_docstrings_and_comments() -> None:
    text = (
        '"""Module doc naming claude-opus-5 is fine."""\n'
        "# a comment with gemini-3-pro is fine\n"
        "def f():\n"
        '    """Function doc: sonnet-4 is fine."""\n'
        '    return {"model": "claude-sonnet-5", "id": "claude-r1-normal", "kind": "gemini-api"}\n'
        'X = "gpt-5"\n'
    )
    assert [v for _, v in model_ids_in(text)] == ["claude-sonnet-5", "gpt-5"]


def test_src_orch_holds_no_model_ids() -> None:
    found = []
    for path in sorted(SRC.rglob("*.py")):
        for line, value in model_ids_in(path.read_text(encoding="utf-8")):
            found.append(f"{path.relative_to(SRC.parent)}:{line}: {value!r}")
    assert not found, "model ids in code (put them in aliases.toml):\n" + "\n".join(found)


# ------------------------------------------------------------ orch-p0 paid checks


def _run(argv: list[str], ctx: ck.CheckContext) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    code = cli.main(argv, context=ctx, isatty=True, input_fn=lambda _p: "no", out=out, err=err)
    return code, out.getvalue(), err.getvalue()


def test_paid_checks_refuse_without_a_model(tmp_path: Path) -> None:
    ctx = ck.CheckContext(aliases_file=tmp_path / "missing.toml", work_root=tmp_path)
    code, out, err = _run(["checks", "run", "--only", "claude-r1-init-auth"], ctx)
    assert code == cli.EXIT_USAGE
    assert "--model claude=" in err and "aliases.toml" in err
    assert out == ""  # refused before the paid gate showed or asked anything


def test_paid_checks_take_the_model_flag(tmp_path: Path) -> None:
    ctx = ck.CheckContext(aliases_file=tmp_path / "missing.toml", work_root=tmp_path)
    argv = ["checks", "run", "--only", "claude-r1-init-auth", "--model", "claude=m-test"]
    code, _, err = _run(argv, ctx)
    assert ctx.models == {"claude": "m-test"}
    assert code == cli.EXIT_USAGE and "모델이 없습니다" not in err  # the gate (no flag) stopped it


@pytest.mark.parametrize("bad", ["claude", "nope=m", "claude="])
def test_model_flag_shape(tmp_path: Path, bad: str) -> None:
    ctx = ck.CheckContext(aliases_file=tmp_path / "missing.toml")
    code, _, err = _run(["checks", "run", "--only", "claude-r1-init-auth", "--model", bad], ctx)
    assert code == cli.EXIT_USAGE and "--model" in err


def test_paid_checks_fall_back_to_the_default_alias(tmp_path: Path) -> None:
    aliases = tmp_path / "aliases.toml"
    aliases.write_text(
        '[harness.claude.default]\nmodel = "m-alias"\nvendor = "anthropic"\n'
        '[harness.agy.default]\nmodel = ""\nvendor = "google"\n',
        encoding="utf-8",
    )
    assert ck.aliases_models(aliases) == {"claude": "m-alias"}
    ctx = ck.CheckContext(aliases_file=aliases, work_root=tmp_path)
    _run(["checks", "run", "--only", "claude-r1-init-auth"], ctx)
    assert ctx.models == {"claude": "m-alias"}
    # agy has no model there: a paid agy check that spends turns is refused.
    ctx = ck.CheckContext(aliases_file=aliases, work_root=tmp_path)
    code, _, err = _run(["checks", "run", "--only", "agy-r1-init"], ctx)
    assert code == cli.EXIT_USAGE and "--model agy=" in err


def test_a_paid_check_without_a_model_fails_clearly() -> None:
    assert ck.CheckContext().model_for("claude") == ck.REPLAY_MODEL  # free: never launched
    with pytest.raises(ck.ModelNotGiven, match="--model claude="):
        ck.CheckContext(paid_confirmed=True).model_for("claude")
    assert ck.CheckContext(paid_confirmed=True, models={"claude": "m"}).model_for("claude") == "m"
